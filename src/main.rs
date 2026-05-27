mod log_parse;
mod ogg_opus;
mod opus;
mod rtp;

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, BufRead, BufReader, BufWriter};
use std::path::PathBuf;

use clap::{Parser, Subcommand};

use log_parse::parse_rtp_dump_line;
use ogg_opus::OggOpusWriter;
use opus::opus_packet_info;
use rtp::{parse_rtp, red_extract_primary, unwrap_seq};

#[derive(Parser)]
#[command(version, about = "Extract OPUS audio from RTP_DUMP log lines.")]
struct Args {
    #[command(subcommand)]
    command: Command,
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
            info.opus_packets.push(OpusRecord { seq: pkt.sequence, opus });
        }
    }
    Ok(res)
}

fn order_packets(pkts: &[OpusRecord]) -> Vec<&[u8]> {
    // Unwrap 16-bit seq numbers (first packet is origin 0), stable-sort by
    // unwrapped value (preserves capture order on ties), and drop consecutive
    // duplicates (retransmits).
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

    let mut out: Vec<&[u8]> = Vec::with_capacity(unwrapped.len());
    let mut last_u: Option<i64> = None;
    for (u, idx) in &unwrapped {
        if Some(*u) == last_u {
            continue;
        }
        last_u = Some(*u);
        out.push(&pkts[*idx].opus);
    }
    out
}

fn stream_duration_samples(ordered: &[&[u8]]) -> (u64, u8) {
    let channels = ordered
        .iter()
        .find(|p| !p.is_empty())
        .map(|p| opus_packet_info(p).1)
        .unwrap_or(1);
    let mut total: u64 = 0;
    for opus in ordered {
        if opus.is_empty() {
            continue;
        }
        total += opus_packet_info(opus).0 as u64;
    }
    (total, channels)
}

fn write_stream(ssrc: u32, ordered: &[&[u8]], out_dir: &PathBuf) -> io::Result<(u64, u8)> {
    let (total_samples, channels) = stream_duration_samples(ordered);
    let path = out_dir.join(format!("{:08x}.opus", ssrc));
    let file = BufWriter::new(File::create(&path)?);
    let mut writer = OggOpusWriter::new(file, ssrc);
    writer.write_header(channels, 0, 48_000)?;

    let mut granule: u64 = 0;
    let n = ordered.len();
    for (idx, opus) in ordered.iter().enumerate() {
        if opus.is_empty() {
            continue;
        }
        granule += opus_packet_info(opus).0 as u64;
        writer.write_audio(opus, granule, idx == n - 1)?;
    }

    let seconds = total_samples as f64 / 48_000.0;
    eprintln!(
        "  {}: {} packets, {} ch, {:.2} s of audio",
        path.file_name().unwrap().to_string_lossy(),
        n,
        channels,
        seconds
    );
    Ok((total_samples, channels))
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

fn cmd_decode(log: &str, output_dir: &PathBuf, opus_pt: u8, red_pt: u8) -> io::Result<()> {
    std::fs::create_dir_all(output_dir)?;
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

    for (ssrc, info) in &res.streams {
        if info.opus_packets.is_empty() {
            continue;
        }
        let ordered = order_packets(&info.opus_packets);
        write_stream(*ssrc, &ordered, output_dir)?;
    }
    Ok(())
}

fn cmd_inspect(log: &str, opus_pt: u8, red_pt: u8) -> io::Result<()> {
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
            let ordered = order_packets(&info.opus_packets);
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
        Command::Decode { log, output_dir, opus_pt, red_pt } => {
            cmd_decode(&log, &output_dir, opus_pt, red_pt)
        }
        Command::Inspect { log, opus_pt, red_pt } => cmd_inspect(&log, opus_pt, red_pt),
    }
}
