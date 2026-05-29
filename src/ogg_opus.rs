use std::io::{self, Write};

const fn build_crc_table() -> [u32; 256] {
    let poly: u32 = 0x04C11DB7;
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut r: u32 = (i as u32) << 24;
        let mut j = 0;
        while j < 8 {
            r = if r & 0x8000_0000 != 0 {
                (r << 1) ^ poly
            } else {
                r << 1
            };
            j += 1;
        }
        table[i] = r;
        i += 1;
    }
    table
}

const CRC_TABLE: [u32; 256] = build_crc_table();

fn ogg_crc(data: &[u8]) -> u32 {
    let mut crc: u32 = 0;
    for &b in data {
        let idx = (((crc >> 24) ^ b as u32) & 0xFF) as usize;
        crc = (crc << 8) ^ CRC_TABLE[idx];
    }
    crc
}

pub struct OggOpusWriter<W: Write> {
    w: W,
    serial: u32,
    page_seq: u32,
}

impl<W: Write> OggOpusWriter<W> {
    pub fn new(w: W, serial: u32) -> Self {
        Self { w, serial, page_seq: 0 }
    }

    fn write_page(&mut self, packet: &[u8], granule: u64, header_type: u8) -> io::Result<()> {
        // Lacing — 0..254 terminates a packet, 255 means "continued".
        let mut segments: Vec<u8> = Vec::new();
        let mut n = packet.len();
        while n >= 255 {
            segments.push(255);
            n -= 255;
        }
        segments.push(n as u8);
        if segments.len() > 255 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "packet too large for a single Ogg page",
            ));
        }

        let mut page = Vec::with_capacity(27 + segments.len() + packet.len());
        page.extend_from_slice(b"OggS");
        page.push(0); // stream structure version
        page.push(header_type);
        page.extend_from_slice(&granule.to_le_bytes());
        page.extend_from_slice(&self.serial.to_le_bytes());
        page.extend_from_slice(&self.page_seq.to_le_bytes());
        page.extend_from_slice(&0u32.to_le_bytes()); // CRC placeholder
        page.push(segments.len() as u8);
        page.extend_from_slice(&segments);
        page.extend_from_slice(packet);

        let crc = ogg_crc(&page);
        page[22..26].copy_from_slice(&crc.to_le_bytes());
        self.w.write_all(&page)?;
        self.page_seq = self.page_seq.wrapping_add(1);
        Ok(())
    }

    pub fn write_header(
        &mut self,
        channels: u8,
        pre_skip: u16,
        input_sample_rate: u32,
    ) -> io::Result<()> {
        self.write_header_multistream(channels, pre_skip, input_sample_rate, 0, 0, 0, &[])
    }

    /// Write OpusHead/OpusTags. `mapping_family == 0` ignores the trailing
    /// stream_count/coupled_count/channel_mapping arguments and emits a plain
    /// mono/stereo header; non-zero families append the channel mapping table.
    pub fn write_header_multistream(
        &mut self,
        channels: u8,
        pre_skip: u16,
        input_sample_rate: u32,
        mapping_family: u8,
        stream_count: u8,
        coupled_count: u8,
        channel_mapping: &[u8],
    ) -> io::Result<()> {
        let mut head = Vec::with_capacity(19 + 2 + channel_mapping.len());
        head.extend_from_slice(b"OpusHead");
        head.push(1); // version
        head.push(channels);
        head.extend_from_slice(&pre_skip.to_le_bytes());
        head.extend_from_slice(&input_sample_rate.to_le_bytes());
        head.extend_from_slice(&0i16.to_le_bytes()); // output gain Q7.8
        head.push(mapping_family);
        if mapping_family != 0 {
            head.push(stream_count);
            head.push(coupled_count);
            head.extend_from_slice(channel_mapping);
        }
        self.write_page(&head, 0, 0x02)?; // BoS

        let vendor: &[u8] = b"rtp-log-decode";
        let mut tags = Vec::with_capacity(8 + 4 + vendor.len() + 4);
        tags.extend_from_slice(b"OpusTags");
        tags.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
        tags.extend_from_slice(vendor);
        tags.extend_from_slice(&0u32.to_le_bytes());
        self.write_page(&tags, 0, 0x00)?;
        Ok(())
    }

    pub fn write_audio(&mut self, packet: &[u8], granule: u64, eos: bool) -> io::Result<()> {
        self.write_page(packet, granule, if eos { 0x04 } else { 0x00 })
    }
}
