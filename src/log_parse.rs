use nom::{
    bytes::complete::{tag, take_while1, take_while_m_n},
    character::complete::{one_of, space1},
    combinator::map_res,
    multi::separated_list1,
    IResult,
};

#[derive(Debug)]
pub struct RtpLine {
    #[allow(dead_code)]
    pub direction: char,
    /// Wall-clock time of the log line, seconds since midnight.
    pub time_s: f64,
    pub bytes: Vec<u8>,
}

fn hex_byte(input: &str) -> IResult<&str, u8> {
    map_res(
        take_while_m_n(2, 2, |c: char| c.is_ascii_hexdigit()),
        |s: &str| u8::from_str_radix(s, 16),
    )(input)
}

fn parse_hms(s: &str) -> Result<f64, &'static str> {
    let mut parts = s.splitn(3, ':');
    let h: u32 = parts.next().ok_or("missing hours")?.parse().map_err(|_| "bad hours")?;
    let m: u32 = parts.next().ok_or("missing minutes")?.parse().map_err(|_| "bad minutes")?;
    let s: f64 = parts.next().ok_or("missing seconds")?.parse().map_err(|_| "bad seconds")?;
    if parts.next().is_some() {
        return Err("extra time field");
    }
    Ok(h as f64 * 3600.0 + m as f64 * 60.0 + s)
}

/// Parse one log line of the form
/// `I 10:31:59.517 000000 90 3f bb c8 ... # RTP_DUMP`
/// Lines that do not match return Err.
pub fn parse_rtp_dump_line(input: &str) -> IResult<&str, RtpLine> {
    let (i, dir) = one_of("IO")(input)?;
    let (i, _) = space1(i)?;
    // HH:MM:SS.fff — digits, colons, dot
    let (i, time_s) = map_res(
        take_while1(|c: char| c.is_ascii_digit() || c == ':' || c == '.'),
        parse_hms,
    )(i)?;
    let (i, _) = space1(i)?;
    // hex offset like 000000
    let (i, _) = take_while1(|c: char| c.is_ascii_hexdigit())(i)?;
    let (i, _) = space1(i)?;
    let (i, bytes) = separated_list1(space1, hex_byte)(i)?;
    let (i, _) = space1(i)?;
    let (i, _) = tag("# RTP_DUMP")(i)?;
    Ok((i, RtpLine { direction: dir, time_s, bytes }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sample_line() {
        let line = "I 10:31:59.517 000000 90 3f bb c8 08 9b d5 01 61 41 dc 79 be de 00 01 10 ff 00 00 6f 48 07 c9 79 c1 24 58 # RTP_DUMP";
        let (_, rec) = parse_rtp_dump_line(line).unwrap();
        assert_eq!(rec.direction, 'I');
        assert_eq!(rec.bytes[0], 0x90);
        assert_eq!(rec.bytes[1], 0x3f);
        assert_eq!(*rec.bytes.last().unwrap(), 0x58);
    }

    #[test]
    fn rejects_non_rtp_dump_line() {
        let line = "I 10:31:59.517 some other log message";
        assert!(parse_rtp_dump_line(line).is_err());
    }
}
