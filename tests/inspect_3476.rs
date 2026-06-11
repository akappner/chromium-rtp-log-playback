use rtp_log_decode::{directions_label, process_stream, scan, stream_duration_samples};

const FIXTURE: &str = "tests/fixtures/3476_rtp_lines.log";

#[test]
fn scan_totals() {
    let res = scan(FIXTURE, 111, 63).unwrap();
    assert_eq!(res.total_dump_lines, 211);
    assert_eq!(res.malformed_lines, 0);
    assert_eq!(res.malformed_rtp, 0);
    assert_eq!(res.streams.len(), 7);
}

#[test]
fn ssrc_426e2dd6_opus_stream() {
    let res = scan(FIXTURE, 111, 63).unwrap();
    let info = res.streams.get(&0x426e2dd6).expect("missing SSRC 426e2dd6");

    assert_eq!(directions_label(&info.directions), "out");

    let total_pkts: u64 = info.pt_counts.values().sum();
    assert_eq!(total_pkts, 202);
    assert_eq!(*info.pt_counts.get(&111).unwrap(), 202);

    assert_eq!(info.opus_packets.len(), 202);
    let ordered = process_stream(&info.opus_packets);
    let (samples, channels) = stream_duration_samples(&ordered);
    let seconds = samples as f64 / 48_000.0;
    let dropped = info.opus_packets.len() - ordered.len();

    assert_eq!(ordered.len(), 202);
    assert_eq!(channels, 1);
    assert!((seconds - 4.04).abs() < 0.01, "expected ~4.04 s, got {:.2}", seconds);
    assert_eq!(dropped, 0);
}

#[test]
fn ssrc_89485524_rtcp_only() {
    let res = scan(FIXTURE, 111, 63).unwrap();
    let info = res.streams.get(&0x89485524).expect("missing SSRC 89485524");

    assert_eq!(directions_label(&info.directions), "out");

    let total_pkts: u64 = info.pt_counts.values().sum();
    assert_eq!(total_pkts, 4);
    assert_eq!(*info.pt_counts.get(&73).unwrap(), 4);
    assert!(info.opus_packets.is_empty());
}

#[test]
fn ssrc_edbd3a64_through_edbd3a68_single_rtcp() {
    let res = scan(FIXTURE, 111, 63).unwrap();
    for ssrc in [0xedbd3a64u32, 0xedbd3a65, 0xedbd3a66, 0xedbd3a67, 0xedbd3a68] {
        let info = res.streams.get(&ssrc).unwrap_or_else(|| panic!("missing SSRC {:08x}", ssrc));
        assert_eq!(directions_label(&info.directions), "out");

        let total_pkts: u64 = info.pt_counts.values().sum();
        assert_eq!(total_pkts, 1, "SSRC {:08x} should have 1 packet", ssrc);
        assert_eq!(*info.pt_counts.get(&72).unwrap(), 1);
        assert!(info.opus_packets.is_empty());
    }
}
