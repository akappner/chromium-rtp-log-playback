pub mod log_parse;
pub mod ogg_opus;
pub mod opus;
pub mod rtp;
#[cfg(feature = "transcode")]
pub mod transcode;

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, BufRead, BufReader};

use log_parse::parse_rtp_dump_line;
use opus::opus_packet_info;
use rtp::{parse_rtp, red_extract_primary, unwrap_seq};

#[derive(Debug)]
pub struct OpusRecord {
    pub seq: u16,
    pub rtp_ts: u32,
    pub frame_time: f64,
    pub direction: char,
    pub opus: Vec<u8>,
}

#[derive(Default, Debug)]
pub struct StreamInfo {
    pub directions: BTreeSet<char>,
    pub pt_counts: BTreeMap<u8, u64>,
    pub opus_packets: Vec<OpusRecord>,
}

#[derive(Default, Debug)]
pub struct ScanResult {
    pub streams: BTreeMap<u32, StreamInfo>,
    pub malformed_lines: u64,
    pub malformed_rtp: u64,
    pub total_dump_lines: u64,
}

#[derive(Debug)]
pub struct OrderedPacket<'a> {
    pub opus: &'a [u8],
    pub rtp_unwrapped: i64,
    pub frame_time: f64,
    pub direction: char,
}

fn open_reader(log: &str) -> io::Result<Box<dyn BufRead>> {
    if log == "-" {
        Ok(Box::new(BufReader::new(io::stdin().lock())))
    } else {
        Ok(Box::new(BufReader::new(File::open(log)?)))
    }
}

pub fn scan(log: &str, opus_pt: u8, red_pt: u8) -> io::Result<ScanResult> {
    scan_reader(open_reader(log)?, opus_pt, red_pt)
}

pub fn scan_reader(reader: impl BufRead, opus_pt: u8, red_pt: u8) -> io::Result<ScanResult> {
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
                direction: parsed.direction,
                opus,
            });
        }
    }
    Ok(res)
}

pub fn process_stream(pkts: &[OpusRecord]) -> Vec<OrderedPacket<'_>> {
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
            direction: rec.direction,
        });
    }
    out
}

pub fn stream_duration_samples(ordered: &[OrderedPacket<'_>]) -> (u64, u8) {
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

pub fn directions_label(dirs: &BTreeSet<char>) -> String {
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

pub fn pt_label(pt: u8, opus_pt: u8, red_pt: u8) -> &'static str {
    if pt == opus_pt {
        "OPUS"
    } else if pt == red_pt {
        "RED"
    } else {
        ""
    }
}
