use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::Path;

use mp3lame_encoder::{
    max_required_buffer_size, Bitrate, Builder, DualPcm, Encoder, FlushNoGap, MonoPcm, Quality,
};
use libopus::{Channels, Decoder};

const SR: u32 = 48_000;
// 120 ms at 48 kHz — covers the longest Opus frame (CELT/SILK 60 ms doubled).
const MAX_SAMPLES_PER_PACKET: usize = 5_760;

fn other_err<E: std::fmt::Display>(ctx: &str, e: E) -> io::Error {
    io::Error::new(io::ErrorKind::Other, format!("{}: {}", ctx, e))
}

fn build_encoder(channels: u8) -> io::Result<Encoder> {
    Builder::new()
        .ok_or_else(|| io::Error::new(io::ErrorKind::Other, "LAME builder init failed"))?
        .with_num_channels(channels)
        .map_err(|e| other_err("LAME channels", format!("{:?}", e)))?
        .with_sample_rate(SR)
        .map_err(|e| other_err("LAME sample rate", format!("{:?}", e)))?
        .with_brate(Bitrate::Kbps320)
        .map_err(|e| other_err("LAME bitrate", format!("{:?}", e)))?
        .with_quality(Quality::Best)
        .map_err(|e| other_err("LAME quality", format!("{:?}", e)))?
        .build()
        .map_err(|e| other_err("LAME build", format!("{:?}", e)))
}

fn flush_encoder<W: Write>(encoder: &mut Encoder, w: &mut W) -> io::Result<()> {
    let mut tail: Vec<u8> = Vec::with_capacity(7_200);
    encoder
        .flush_to_vec::<FlushNoGap>(&mut tail)
        .map_err(|e| other_err("LAME flush", format!("{:?}", e)))?;
    w.write_all(&tail)
}

/// Decode each mono Opus `packet` and encode the resulting PCM to a 320 kbit
/// mono MP3 at `path`. Empty packets are skipped.
pub fn write_mono_mp3<'a, I>(path: &Path, packets: I) -> io::Result<()>
where
    I: IntoIterator<Item = &'a [u8]>,
{
    let mut decoder =
        Decoder::new(SR, Channels::Mono).map_err(|e| other_err("opus decoder", e))?;
    let mut encoder = build_encoder(1)?;
    let mut w = BufWriter::new(File::create(path)?);
    let mut pcm = vec![0i16; MAX_SAMPLES_PER_PACKET];

    for packet in packets {
        if packet.is_empty() {
            continue;
        }
        let n = decoder
            .decode(packet, &mut pcm, false)
            .map_err(|e| other_err("opus decode", e))?;
        let mut out: Vec<u8> = Vec::with_capacity(max_required_buffer_size(n));
        encoder
            .encode_to_vec(MonoPcm(&pcm[..n]), &mut out)
            .map_err(|e| other_err("mp3 encode", format!("{:?}", e)))?;
        w.write_all(&out)?;
    }
    flush_encoder(&mut encoder, &mut w)?;
    w.flush()
}

/// Decode each per-slot pair of mono Opus packets (left, right) and encode the
/// interleaved PCM to a 320 kbit stereo MP3 at `path`. Each pair must produce
/// the same per-channel sample count.
pub fn write_stereo_mp3<'a, I>(path: &Path, slots: I) -> io::Result<()>
where
    I: IntoIterator<Item = (&'a [u8], &'a [u8])>,
{
    let mut dec_l =
        Decoder::new(SR, Channels::Mono).map_err(|e| other_err("opus decoder L", e))?;
    let mut dec_r =
        Decoder::new(SR, Channels::Mono).map_err(|e| other_err("opus decoder R", e))?;
    let mut encoder = build_encoder(2)?;
    let mut w = BufWriter::new(File::create(path)?);
    let mut pcm_l = vec![0i16; MAX_SAMPLES_PER_PACKET];
    let mut pcm_r = vec![0i16; MAX_SAMPLES_PER_PACKET];

    for (l, r) in slots {
        let nl = dec_l
            .decode(l, &mut pcm_l, false)
            .map_err(|e| other_err("opus decode L", e))?;
        let nr = dec_r
            .decode(r, &mut pcm_r, false)
            .map_err(|e| other_err("opus decode R", e))?;
        let n = nl.min(nr);
        let mut out: Vec<u8> = Vec::with_capacity(max_required_buffer_size(n));
        encoder
            .encode_to_vec(
                DualPcm {
                    left: &pcm_l[..n],
                    right: &pcm_r[..n],
                },
                &mut out,
            )
            .map_err(|e| other_err("mp3 encode", format!("{:?}", e)))?;
        w.write_all(&out)?;
    }
    flush_encoder(&mut encoder, &mut w)?;
    w.flush()
}
