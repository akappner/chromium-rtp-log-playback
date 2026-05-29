mod log_parse;
mod ogg_opus;
mod opus;
mod rtp;
mod transcode;

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, BufRead, BufReader, BufWriter};
use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};

use log_parse::parse_rtp_dump_line;
use ogg_opus::OggOpusWriter;
use opus::{opus_packet_info, silence_packet, to_self_delimited};
use rtp::{parse_rtp, red_extract_primary, unwrap_seq};

#[derive(Parser)]
#[command(version, about = "Extract OPUS audio from RTP_DUMP log lines.")]
struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum TranscodeFormat {
    /// 320 kbit CBR MP3 at 48 kHz via libmp3lame.
    Mp3,
}

#[derive(Subcommand)]
enum Command {
    /// Write one Ogg/Opus file per SSRC.
    Decode {
        /// Log file containing RTP_DUMP lines (use `-` for stdin).
        log: String,
        /// Output directory.
        #[arg(short, long, default_value = ".")]
        output_dir: PathBuf,
        /// OPUS payload type.
        #[arg(long, default_value_t = 111)]
        opus_pt: u8,
        /// RED payload type (RFC 2198 carrying OPUS).
        #[arg(long, default_value_t = 63)]
        red_pt: u8,
        /// Also write a stereo {ssrc1_ssrc2}.opus mixing the two captured
        /// streams (lower SSRC on left, higher on right). Requires exactly
        /// 2 streams, mono on both sides, and a consistent frame duration.
        #[arg(long)]
        merge: bool,
        /// Also emit a transcoded copy of every output file in the chosen
        /// format. Currently only `mp3` (320 kbit CBR, 48 kHz) is supported.
        #[arg(long, value_enum)]
        transcode: Option<TranscodeFormat>,
    },
    /// Show the streams in a log without writing any audio.
    Inspect {
        /// Log file containing RTP_DUMP lines (use `-` for stdin).
        log: String,
        /// OPUS payload type used when computing duration.
        #[arg(long, default_value_t = 111)]
        opus_pt: u8,
        /// RED payload type used when computing duration.
        #[arg(long, default_value_t = 63)]
        red_pt: u8,
    },
}

#[derive(Debug)]
struct OpusRecord {
    seq: u16,
    rtp_ts: u32,
    frame_time: f64,
    opus: Vec<u8>,
}

#[derive(Default, Debug)]
struct StreamInfo {
    directions: BTreeSet<char>,
    pt_counts: BTreeMap<u8, u64>,
    opus_packets: Vec<OpusRecord>,
}

#[derive(Default, Debug)]
struct ScanResult {
    streams: BTreeMap<u32, StreamInfo>,
    malformed_lines: u64,
    malformed_rtp: u64,
    total_dump_lines: u64,
}

/// One Opus packet after sequence-unwrap, sort, and dedup. Carries enough
/// metadata to drive both per-SSRC export and cross-stream slot alignment.
#[derive(Debug)]
struct OrderedPacket<'a> {
    opus: &'a [u8],
    rtp_unwrapped: i64,
    frame_time: f64,
}

fn open_reader(log: &str) -> io::Result<Box<dyn BufRead>> {
    if log == "-" {
        Ok(Box::new(BufReader::new(io::stdin().lock())))
    } else {
        Ok(Box::new(BufReader::new(File::open(log)?)))
    }
}

fn scan(log: &str, opus_pt: u8, red_pt: u8) -> io::Result<ScanResult> {
    let reader = open_reader(log)?;
    let mut res = ScanResult::default();

    for line in reader.lines() {
        let line = line?;
        if !line.contains("RTP_DUMP") {
            continue;
        }
        res.total_dump_lines += 1;
        let parsed = match parse_rtp_dump_line(&line) {
            Ok((_, p)) => p,
            Err(_) => {
                res.malformed_lines += 1;
                continue;
            }
        };
        let pkt = match parse_rtp(&parsed.bytes) {
            Some(p) => p,
            None => {
                res.malformed_rtp += 1;
                continue;
            }
        };

        let info = res.streams.entry(pkt.ssrc).or_default();
        info.directions.insert(parsed.direction);
        *info.pt_counts.entry(pkt.payload_type).or_insert(0) += 1;

        let opus = if pkt.payload_type == opus_pt {
            Some(pkt.payload)
        } else if pkt.payload_type == red_pt {
            red_extract_primary(&pkt.payload, opus_pt)
        } else {
            None
        };
        if let Some(opus) = opus {
            info.opus_packets.push(OpusRecord {
                seq: pkt.sequence,
                rtp_ts: pkt.timestamp,
                frame_time: parsed.time_s,
                opus,
            });
        }
    }
    Ok(res)
}

fn process_stream(pkts: &[OpusRecord]) -> Vec<OrderedPacket<'_>> {
    // Unwrap 16-bit seq numbers (first packet is origin 0), stable-sort by
    // unwrapped value (preserves capture order on ties), then dedupe consecutive
    // duplicates (retransmits) while accumulating signed 32-bit RTP-timestamp
    // deltas across the sorted sequence.
    let mut unwrapped: Vec<(i64, usize)> = Vec::with_capacity(pkts.len());
    let mut prev_u: i64 = 0;
    let mut prev_s: u16 = pkts.first().map(|r| r.seq).unwrap_or(0);
    for (i, r) in pkts.iter().enumerate() {
        let u = if i == 0 { 0 } else { unwrap_seq(prev_u, prev_s, r.seq) };
        unwrapped.push((u, i));
        prev_u = u;
        prev_s = r.seq;
    }
    unwrapped.sort_by_key(|&(u, _)| u);

    let mut out: Vec<OrderedPacket<'_>> = Vec::with_capacity(unwrapped.len());
    let mut last_u: Option<i64> = None;
    let mut rtp_u: i64 = 0;
    let mut prev_rtp: Option<u32> = None;
    for (u, idx) in &unwrapped {
        if Some(*u) == last_u {
            continue;
        }
        last_u = Some(*u);
        let rec = &pkts[*idx];
        rtp_u = match prev_rtp {
            None => 0,
            Some(p) => {
                let diff = rec.rtp_ts.wrapping_sub(p) as i64;
                let signed = if diff >= 0x8000_0000 { diff - 0x1_0000_0000 } else { diff };
                rtp_u + signed
            }
        };
        prev_rtp = Some(rec.rtp_ts);
        out.push(OrderedPacket {
            opus: &rec.opus,
            rtp_unwrapped: rtp_u,
            frame_time: rec.frame_time,
        });
    }
    out
}

fn stream_duration_samples(ordered: &[OrderedPacket<'_>]) -> (u64, u8) {
    let channels = ordered
        .iter()
        .find(|p| !p.opus.is_empty())
        .map(|p| opus_packet_info(p.opus).1)
        .unwrap_or(1);
    let mut total: u64 = 0;
    for p in ordered {
        if p.opus.is_empty() {
            continue;
        }
        total += opus_packet_info(p.opus).0 as u64;
    }
    (total, channels)
}

fn write_stream(
    ssrc: u32,
    ordered: &[OrderedPacket<'_>],
    out_dir: &PathBuf,
    transcode: Option<TranscodeFormat>,
) -> io::Result<()> {
    let (total_samples, channels) = stream_duration_samples(ordered);
    let path = out_dir.join(format!("{:08x}.opus", ssrc));
    let file = BufWriter::new(File::create(&path)?);
    let mut writer = OggOpusWriter::new(file, ssrc);
    writer.write_header(channels, 0, 48_000)?;

    let mut granule: u64 = 0;
    let n = ordered.len();
    for (idx, p) in ordered.iter().enumerate() {
        if p.opus.is_empty() {
            continue;
        }
        granule += opus_packet_info(p.opus).0 as u64;
        writer.write_audio(p.opus, granule, idx == n - 1)?;
    }

    let seconds = total_samples as f64 / 48_000.0;
    eprintln!(
        "  {}: {} packets, {} ch, {:.2} s of audio",
        path.file_name().unwrap().to_string_lossy(),
        n,
        channels,
        seconds
    );

    if let Some(TranscodeFormat::Mp3) = transcode {
        if channels != 1 {
            eprintln!(
                "    skipped mp3 transcode for {:08x}: only mono streams supported",
                ssrc
            );
        } else {
            let mp3_path = path.with_extension("mp3");
            transcode::write_mono_mp3(&mp3_path, ordered.iter().map(|p| p.opus))?;
            eprintln!(
                "  {}: 320 kbit mono mp3",
                mp3_path.file_name().unwrap().to_string_lossy()
            );
        }
    }
    Ok(())
}

fn directions_label(dirs: &BTreeSet<char>) -> String {
    let mut s = String::new();
    if dirs.contains(&'I') {
        s.push_str("in");
    }
    if dirs.contains(&'O') {
        if !s.is_empty() {
            s.push('/');
        }
        s.push_str("out");
    }
    if s.is_empty() {
        s.push('-');
    }
    s
}

fn pt_label(pt: u8, opus_pt: u8, red_pt: u8) -> &'static str {
    if pt == opus_pt {
        "OPUS"
    } else if pt == red_pt {
        "RED"
    } else {
        ""
    }
}

fn input_label(log: &str) -> String {
    if log == "-" { "stdin".to_string() } else { log.to_string() }
}

fn cmd_decode(
    log: &str,
    output_dir: &PathBuf,
    opus_pt: u8,
    red_pt: u8,
    merge: bool,
    transcode: Option<TranscodeFormat>,
) -> io::Result<()> {
    std::fs::create_dir_all(output_dir)?;
    eprintln!("Reading {}…", input_label(log));
    let res = scan(log, opus_pt, red_pt)?;
    eprintln!(
        "scanned {} RTP_DUMP lines ({} malformed log lines, {} malformed RTP)",
        res.total_dump_lines, res.malformed_lines, res.malformed_rtp
    );

    let mut skipped: BTreeMap<u8, u64> = BTreeMap::new();
    for info in res.streams.values() {
        for (&pt, &n) in &info.pt_counts {
            if pt != opus_pt && pt != red_pt {
                *skipped.entry(pt).or_insert(0) += n;
            }
        }
    }
    for (pt, n) in &skipped {
        eprintln!("  skipped {} packets with PT={}", n, pt);
    }

    if res.streams.iter().all(|(_, s)| s.opus_packets.is_empty()) {
        eprintln!("No OPUS/RED RTP packets found.");
        std::process::exit(1);
    }

    let mut processed: BTreeMap<u32, Vec<OrderedPacket<'_>>> = BTreeMap::new();
    for (ssrc, info) in &res.streams {
        if info.opus_packets.is_empty() {
            continue;
        }
        processed.insert(*ssrc, process_stream(&info.opus_packets));
    }

    for (ssrc, ordered) in &processed {
        write_stream(*ssrc, ordered, output_dir, transcode)?;
    }

    if merge {
        return write_merge(&processed, output_dir, transcode);
    }

    Ok(())
}

fn write_merge(
    processed: &BTreeMap<u32, Vec<OrderedPacket<'_>>>,
    out_dir: &PathBuf,
    transcode: Option<TranscodeFormat>,
) -> io::Result<()> {
    if processed.len() != 2 {
        eprintln!(
            "--merge requires exactly 2 streams; found {}",
            processed.len()
        );
        std::process::exit(1);
    }

    // BTreeMap iteration is sorted by key, so the first entry is the lower
    // SSRC (left), the second is the higher (right).
    let mut it = processed.iter();
    let (&left_ssrc, left) = it.next().unwrap();
    let (&right_ssrc, right) = it.next().unwrap();

    let (sp_l, ch_l) = match stream_profile(left_ssrc, left) {
        Some(v) => v,
        None => std::process::exit(1),
    };
    let (sp_r, ch_r) = match stream_profile(right_ssrc, right) {
        Some(v) => v,
        None => std::process::exit(1),
    };
    if sp_l != sp_r {
        eprintln!(
            "--merge: streams use different frame durations ({} vs {} samples)",
            sp_l, sp_r
        );
        std::process::exit(1);
    }
    if ch_l != 1 || ch_r != 1 {
        eprintln!(
            "--merge: both streams must be mono (got {} and {} channels)",
            ch_l, ch_r
        );
        std::process::exit(1);
    }
    let samples_per_packet = sp_l;

    // Pin a global sample grid using the earlier stream's first-packet
    // arrival time as the origin. Within each stream, RTP timestamps give
    // sample-accurate spacing; across streams, the wall-clock time of the
    // first packet is the only common reference we have.
    let first_l = left.first().map(|p| p.frame_time).unwrap_or(0.0);
    let first_r = right.first().map(|p| p.frame_time).unwrap_or(0.0);
    let ref_time = first_l.min(first_r);

    let slots_l = slot_map(left, ref_time, samples_per_packet);
    let slots_r = slot_map(right, ref_time, samples_per_packet);
    if slots_l.is_empty() || slots_r.is_empty() {
        eprintln!("--merge: one of the streams has no decodable packets");
        std::process::exit(1);
    }

    let start = *slots_l.keys().next().unwrap().min(slots_r.keys().next().unwrap());
    let end = *slots_l.keys().next_back().unwrap().max(slots_r.keys().next_back().unwrap());

    let silence_toc = match silence_packet(samples_per_packet) {
        Some(t) => [t],
        None => {
            eprintln!(
                "--merge: no canned silence packet for {} samples at 48 kHz",
                samples_per_packet
            );
            std::process::exit(1);
        }
    };
    let silence: &[u8] = &silence_toc;

    let merge_path = out_dir.join(format!("{:08x}_{:08x}.opus", left_ssrc, right_ssrc));
    let file = BufWriter::new(File::create(&merge_path)?);
    let serial = (left_ssrc ^ right_ssrc) & 0xFFFF_FFFF;
    let mut writer = OggOpusWriter::new(file, serial);
    writer.write_header_multistream(2, 0, 48_000, 255, 2, 0, &[0, 1])?;

    let mut granule: u64 = 0;
    let n_slots: i64 = end - start + 1;
    for (i, slot) in (start..=end).enumerate() {
        let p_l = slots_l.get(&slot).copied().unwrap_or(silence);
        let p_r = slots_r.get(&slot).copied().unwrap_or(silence);
        let mut combined = match to_self_delimited(p_l) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("--merge: cannot self-delimit left packet: {}", e);
                std::process::exit(1);
            }
        };
        combined.extend_from_slice(p_r);
        granule += samples_per_packet as u64;
        writer.write_audio(&combined, granule, i as i64 == n_slots - 1)?;
    }

    let seconds = (n_slots as u64 * samples_per_packet as u64) as f64 / 48_000.0;
    eprintln!(
        "  {}: {} packets, 2 ch, {:.2} s of audio (L={:08x} R={:08x})",
        merge_path.file_name().unwrap().to_string_lossy(),
        n_slots,
        seconds,
        left_ssrc,
        right_ssrc
    );

    if let Some(TranscodeFormat::Mp3) = transcode {
        let mp3_path = merge_path.with_extension("mp3");
        let slots_iter = (start..=end).map(|slot| {
            let l = slots_l.get(&slot).copied().unwrap_or(silence);
            let r = slots_r.get(&slot).copied().unwrap_or(silence);
            (l, r)
        });
        transcode::write_stereo_mp3(&mp3_path, slots_iter)?;
        eprintln!(
            "  {}: 320 kbit stereo mp3",
            mp3_path.file_name().unwrap().to_string_lossy()
        );
    }
    Ok(())
}

/// Returns (samples_per_packet, channels) if the stream has a single
/// consistent frame duration, else prints the conflict and returns None.
fn stream_profile(ssrc: u32, pkts: &[OrderedPacket<'_>]) -> Option<(u32, u8)> {
    let mut sp: Option<u32> = None;
    let mut ch: u8 = 1;
    for p in pkts {
        if p.opus.is_empty() {
            continue;
        }
        let (s, c) = opus_packet_info(p.opus);
        match sp {
            None => {
                sp = Some(s);
                ch = c;
            }
            Some(existing) if existing != s => {
                eprintln!(
                    "--merge: stream {:08x} mixes frame durations ({} vs {} samples); not supported",
                    ssrc, existing, s
                );
                return None;
            }
            Some(_) => {}
        }
    }
    sp.map(|s| (s, ch))
}

fn slot_map<'a>(
    pkts: &'a [OrderedPacket<'a>],
    ref_time: f64,
    samples_per_packet: u32,
) -> BTreeMap<i64, &'a [u8]> {
    let mut map: BTreeMap<i64, &'a [u8]> = BTreeMap::new();
    let first = match pkts.first() {
        Some(p) => p,
        None => return map,
    };
    let base = ((first.frame_time - ref_time) * 48_000.0).round() as i64;
    let denom = samples_per_packet as i64;
    for p in pkts {
        if p.opus.is_empty() {
            continue;
        }
        let slot = (p.rtp_unwrapped + base).div_euclid(denom);
        map.entry(slot).or_insert(p.opus);
    }
    map
}

fn cmd_inspect(log: &str, opus_pt: u8, red_pt: u8) -> io::Result<()> {
    println!("Reading {}…", input_label(log));
    let res = scan(log, opus_pt, red_pt)?;
    println!(
        "scanned {} RTP_DUMP lines ({} malformed log lines, {} malformed RTP)",
        res.total_dump_lines, res.malformed_lines, res.malformed_rtp
    );
    println!("found {} stream(s):", res.streams.len());
    println!();

    for (ssrc, info) in &res.streams {
        println!("  SSRC {:08x}  ({})", ssrc, directions_label(&info.directions));
        let total_pkts: u64 = info.pt_counts.values().sum();
        let pt_summary: Vec<String> = info
            .pt_counts
            .iter()
            .map(|(pt, n)| {
                let lbl = pt_label(*pt, opus_pt, red_pt);
                if lbl.is_empty() {
                    format!("pt={} ({})", pt, n)
                } else {
                    format!("pt={} {} ({})", pt, lbl, n)
                }
            })
            .collect();
        println!("    packets:       {} total  [{}]", total_pkts, pt_summary.join(", "));

        if !info.opus_packets.is_empty() {
            let ordered = process_stream(&info.opus_packets);
            let (samples, channels) = stream_duration_samples(&ordered);
            let seconds = samples as f64 / 48_000.0;
            let dropped = info.opus_packets.len().saturating_sub(ordered.len());
            println!(
                "    opus:          {} packets, {} ch, {:.2} s  ({} duplicate{})",
                ordered.len(),
                channels,
                seconds,
                dropped,
                if dropped == 1 { "" } else { "s" }
            );
        } else {
            println!("    opus:          (no OPUS/RED packets)");
        }
        println!();
    }

    Ok(())
}

fn main() -> io::Result<()> {
    let args = Args::parse();
    match args.command {
        Command::Decode { log, output_dir, opus_pt, red_pt, merge, transcode } => {
            cmd_decode(&log, &output_dir, opus_pt, red_pt, merge, transcode)
        }
        Command::Inspect { log, opus_pt, red_pt } => cmd_inspect(&log, opus_pt, red_pt),
    }
}
