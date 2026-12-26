use std::io::{self, Write};

const EBML_UNKNOWN_SIZE: [u8; 8] = [0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF];
const CLUSTER_ROLL_INTERVAL_MS: u64 = 30_000;

// EBML / Matroska Element IDs
const ID_EBML: u32 = 0x1A45_DFA3;
const ID_EBML_VERSION: u32 = 0x4286;
const ID_EBML_READ_VERSION: u32 = 0x42F7;
const ID_EBML_MAX_ID_LENGTH: u32 = 0x42F2;
const ID_EBML_MAX_SIZE_LENGTH: u32 = 0x42F3;
const ID_DOC_TYPE: u32 = 0x4282;
const ID_DOC_TYPE_VERSION: u32 = 0x4287;
const ID_DOC_TYPE_READ_VERSION: u32 = 0x4285;

const ID_SEGMENT: u32 = 0x1853_8067;
const ID_INFO: u32 = 0x1549_A966;
const ID_TIMESTAMP_SCALE: u32 = 0x2AD7_B1;
const ID_MUXING_APP: u32 = 0x4D80;
const ID_WRITING_APP: u32 = 0x5741;

const ID_TRACKS: u32 = 0x1654_AE6B;
const ID_TRACK_ENTRY: u32 = 0xAE;
const ID_TRACK_NUMBER: u32 = 0xD7;
const ID_TRACK_UID: u32 = 0x73C5;
const ID_TRACK_TYPE: u32 = 0x83;
const ID_FLAG_LACING: u32 = 0x9C;
const ID_CODEC_ID: u32 = 0x86;
const ID_CODEC_PRIVATE: u32 = 0x63A2;
const ID_VIDEO: u32 = 0xE0;
const ID_PIXEL_WIDTH: u32 = 0xB0;
const ID_PIXEL_HEIGHT: u32 = 0xBA;

const ID_CLUSTER: u32 = 0x1F43_B675;
const ID_TIMESTAMP: u32 = 0xE7;
const ID_SIMPLE_BLOCK: u32 = 0xA3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MkvVideoCodec {
    /// Uncompressed 32-bit BGRA/BGRx raw video (`V_MS/VFW/FOURCC` BI_RGB 32-bit, zero re-encoding overhead into ffmpeg pipe).
    RawBgra32,
    /// Annex-B / AVCC H.264 bitstream (`V_MPEG4/ISO/AVC`, reusable by B-M1c VA-API encoder).
    H264,
}

/// Streaming VFR-safe Matroska (EBML/MKV) writer with real per-frame millisecond PTS timestamps.
pub struct MkvWriter<W: Write> {
    writer: W,
    cluster_start_ms: Option<u64>,
    last_pts_ms: u64,
}

impl<W: Write> MkvWriter<W> {
    pub fn new_video(
        mut writer: W,
        width: u32,
        height: u32,
        codec: MkvVideoCodec,
        codec_private: Option<&[u8]>,
    ) -> io::Result<Self> {
        if width == 0 || height == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "MKV video dimensions must be non-zero",
            ));
        }

        write_ebml_header(&mut writer)?;

        // Streaming Segment with unknown size so ffmpeg reads frames progressively from pipe:0.
        write_vint_id(&mut writer, ID_SEGMENT)?;
        writer.write_all(&EBML_UNKNOWN_SIZE)?;

        write_segment_info(&mut writer)?;
        write_tracks(&mut writer, width, height, codec, codec_private)?;
        writer.flush()?;

        Ok(Self { writer, cluster_start_ms: None, last_pts_ms: 0 })
    }

    /// Writes a single frame/packet with exact monotonic presentation timestamp in milliseconds.
    /// Automatically starts a new MKV Cluster when `pts_ms - cluster_start_ms >= 30_000` (or first frame).
    pub fn write_frame(&mut self, pts_ms: u64, keyframe: bool, data: &[u8]) -> io::Result<()> {
        let pts_ms = pts_ms.max(self.last_pts_ms);
        self.last_pts_ms = pts_ms;

        let start_new_cluster = match self.cluster_start_ms {
            None => true,
            Some(start_ms) => pts_ms - start_ms >= CLUSTER_ROLL_INTERVAL_MS,
        };

        if start_new_cluster {
            write_vint_id(&mut self.writer, ID_CLUSTER)?;
            self.writer.write_all(&EBML_UNKNOWN_SIZE)?;
            write_uint_element(&mut self.writer, ID_TIMESTAMP, pts_ms)?;
            self.cluster_start_ms = Some(pts_ms);
        }

        let cluster_start = self.cluster_start_ms.unwrap_or(pts_ms);
        let rel_pts = (pts_ms - cluster_start) as i16;
        let rel_be = rel_pts.to_be_bytes();
        let flags = if keyframe { 0x80 } else { 0x00 };

        let block_payload_len = 4u64.checked_add(data.len() as u64).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "MKV SimpleBlock size overflow")
        })?;

        write_vint_id(&mut self.writer, ID_SIMPLE_BLOCK)?;
        write_vint_size(&mut self.writer, block_payload_len)?;
        // Track 1 as EBML VINT (`0x81`), relative i16 timestamp, flags, then raw frame slice directly.
        self.writer
            .write_all(&[0x81, rel_be[0], rel_be[1], flags])?;
        self.writer.write_all(data)?;
        Ok(())
    }

    pub fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }

    pub fn into_inner(self) -> W {
        self.writer
    }
}

pub(crate) fn write_vint_id<W: Write>(writer: &mut W, id: u32) -> io::Result<()> {
    let bytes = id.to_be_bytes();
    let start = if id <= 0xFF {
        3
    } else if id <= 0xFFFF {
        2
    } else if id <= 0x00FF_FFFF {
        1
    } else {
        0
    };
    writer.write_all(&bytes[start..])
}

/// Encodes an EBML VINT data size (1..=8 bytes), avoiding all-1s unknown-size sentinels.
pub(crate) fn encode_vint_size(size: u64) -> io::Result<([u8; 8], usize)> {
    for width in 1..=8usize {
        let bits = 7 * width;
        let max_val = (1u64 << bits) - 2;
        if size <= max_val {
            let marker = 1u64 << bits;
            let encoded = (marker | size).to_be_bytes();
            let mut out = [0u8; 8];
            out[..width].copy_from_slice(&encoded[8 - width..]);
            return Ok((out, width));
        }
    }
    Err(io::Error::new(io::ErrorKind::InvalidInput, "EBML VINT size exceeds 56-bit maximum"))
}

pub(crate) fn write_vint_size<W: Write>(writer: &mut W, size: u64) -> io::Result<()> {
    let (buf, len) = encode_vint_size(size)?;
    writer.write_all(&buf[..len])
}

fn write_uint_element<W: Write>(writer: &mut W, id: u32, value: u64) -> io::Result<()> {
    let bytes = value.to_be_bytes();
    let first_nonzero = bytes.iter().position(|&b| b != 0).unwrap_or(7);
    let slice = &bytes[first_nonzero..];
    write_vint_id(writer, id)?;
    write_vint_size(writer, slice.len() as u64)?;
    writer.write_all(slice)
}

fn write_str_element<W: Write>(writer: &mut W, id: u32, value: &str) -> io::Result<()> {
    write_bytes_element(writer, id, value.as_bytes())
}

fn write_bytes_element<W: Write>(writer: &mut W, id: u32, value: &[u8]) -> io::Result<()> {
    write_vint_id(writer, id)?;
    write_vint_size(writer, value.len() as u64)?;
    writer.write_all(value)
}

fn write_master_element<W: Write>(writer: &mut W, id: u32, payload: &[u8]) -> io::Result<()> {
    write_vint_id(writer, id)?;
    write_vint_size(writer, payload.len() as u64)?;
    writer.write_all(payload)
}

fn write_ebml_header<W: Write>(writer: &mut W) -> io::Result<()> {
    let mut buf = Vec::with_capacity(64);
    write_uint_element(&mut buf, ID_EBML_VERSION, 1)?;
    write_uint_element(&mut buf, ID_EBML_READ_VERSION, 1)?;
    write_uint_element(&mut buf, ID_EBML_MAX_ID_LENGTH, 4)?;
    write_uint_element(&mut buf, ID_EBML_MAX_SIZE_LENGTH, 8)?;
    write_str_element(&mut buf, ID_DOC_TYPE, "matroska")?;
    write_uint_element(&mut buf, ID_DOC_TYPE_VERSION, 4)?;
    write_uint_element(&mut buf, ID_DOC_TYPE_READ_VERSION, 2)?;
    write_master_element(writer, ID_EBML, &buf)
}

fn write_segment_info<W: Write>(writer: &mut W) -> io::Result<()> {
    let mut buf = Vec::with_capacity(64);
    // 1_000_000 ns = 1 ms timestamp scale
    write_uint_element(&mut buf, ID_TIMESTAMP_SCALE, 1_000_000)?;
    write_str_element(&mut buf, ID_MUXING_APP, "tema-shell")?;
    write_str_element(&mut buf, ID_WRITING_APP, "tema-shell")?;
    write_master_element(writer, ID_INFO, &buf)
}

fn build_bitmap_info_header(width: u32, height: u32) -> io::Result<[u8; 40]> {
    let bi_width = i32::try_from(width).map_err(|_| {
        io::Error::new(io::ErrorKind::InvalidInput, "MKV width exceeds BITMAPINFOHEADER i32 range")
    })?;
    let bi_height_abs = i32::try_from(height).map_err(|_| {
        io::Error::new(io::ErrorKind::InvalidInput, "MKV height exceeds BITMAPINFOHEADER i32 range")
    })?;
    // Negative height indicates top-down BGRA32 scanline order.
    let bi_height = -bi_height_abs;
    let bi_size_image = width.saturating_mul(height).saturating_mul(4);

    let mut hdr = [0u8; 40];
    hdr[0..4].copy_from_slice(&40u32.to_le_bytes()); // biSize
    hdr[4..8].copy_from_slice(&bi_width.to_le_bytes()); // biWidth
    hdr[8..12].copy_from_slice(&bi_height.to_le_bytes()); // biHeight
    hdr[12..14].copy_from_slice(&1u16.to_le_bytes()); // biPlanes
    hdr[14..16].copy_from_slice(&32u16.to_le_bytes()); // biBitCount
    hdr[16..20].copy_from_slice(&0u32.to_le_bytes()); // biCompression = BI_RGB
    hdr[20..24].copy_from_slice(&bi_size_image.to_le_bytes()); // biSizeImage
    Ok(hdr)
}

fn write_tracks<W: Write>(
    writer: &mut W,
    width: u32,
    height: u32,
    codec: MkvVideoCodec,
    codec_private: Option<&[u8]>,
) -> io::Result<()> {
    let mut video_buf = Vec::with_capacity(16);
    write_uint_element(&mut video_buf, ID_PIXEL_WIDTH, u64::from(width))?;
    write_uint_element(&mut video_buf, ID_PIXEL_HEIGHT, u64::from(height))?;

    let mut entry_buf = Vec::with_capacity(128);
    write_uint_element(&mut entry_buf, ID_TRACK_NUMBER, 1)?;
    write_uint_element(&mut entry_buf, ID_TRACK_UID, 1)?;
    write_uint_element(&mut entry_buf, ID_TRACK_TYPE, 1)?;
    write_uint_element(&mut entry_buf, ID_FLAG_LACING, 0)?;

    match codec {
        MkvVideoCodec::RawBgra32 => {
            write_str_element(&mut entry_buf, ID_CODEC_ID, "V_MS/VFW/FOURCC")?;
            let bih = build_bitmap_info_header(width, height)?;
            write_bytes_element(&mut entry_buf, ID_CODEC_PRIVATE, &bih)?;
        }
        MkvVideoCodec::H264 => {
            write_str_element(&mut entry_buf, ID_CODEC_ID, "V_MPEG4/ISO/AVC")?;
            if let Some(cp) = codec_private {
                write_bytes_element(&mut entry_buf, ID_CODEC_PRIVATE, cp)?;
            }
        }
    }

    write_master_element(&mut entry_buf, ID_VIDEO, &video_buf)?;

    let mut tracks_buf = Vec::with_capacity(entry_buf.len() + 8);
    write_master_element(&mut tracks_buf, ID_TRACK_ENTRY, &entry_buf)?;
    write_master_element(writer, ID_TRACKS, &tracks_buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_vint_id(buf: &[u8]) -> (u32, usize) {
        let first = buf[0];
        let width = first.leading_zeros() as usize + 1;
        let mut val = 0u32;
        for &b in &buf[..width] {
            val = (val << 8) | u32::from(b);
        }
        (val, width)
    }

    fn read_vint_size(buf: &[u8]) -> (Option<u64>, usize) {
        let first = buf[0];
        let width = first.leading_zeros() as usize + 1;
        let mask = (1u8 << (8 - width)) - 1;
        let mut val = u64::from(first & mask);
        let mut all_ones = (first & mask) == mask;
        for &b in &buf[1..width] {
            val = (val << 8) | u64::from(b);
            if b != 0xFF {
                all_ones = false;
            }
        }
        if all_ones {
            (None, width)
        } else {
            (Some(val), width)
        }
    }

    fn read_uint(bytes: &[u8]) -> u64 {
        let mut val = 0u64;
        for &b in bytes {
            val = (val << 8) | u64::from(b);
        }
        val
    }

    fn parse_elements(mut data: &[u8]) -> Vec<(u32, Option<Vec<u8>>)> {
        let mut out = Vec::new();
        while !data.is_empty() {
            let (id, id_len) = read_vint_id(data);
            data = &data[id_len..];
            let (size_opt, size_len) = read_vint_size(data);
            data = &data[size_len..];
            match size_opt {
                Some(sz) => {
                    let sz = sz as usize;
                    out.push((id, Some(data[..sz].to_vec())));
                    data = &data[sz..];
                }
                None => {
                    out.push((id, None));
                    break;
                }
            }
        }
        out
    }

    #[test]
    fn ebml_vint_size_encodes_1_to_4_bytes_without_unknown_sentinel() {
        let cases: &[(u64, &[u8])] = &[
            (0, &[0x80]),
            (126, &[0xFE]),
            // 127 = (1<<7)-1 MUST NOT produce 0xFF (unknown sentinel), rolls to 2 bytes.
            (127, &[0x40, 0x7F]),
            (16_382, &[0x7F, 0xFE]),
            // 16_383 = (1<<14)-1 MUST NOT produce 0x7F,0xFF, rolls to 3 bytes.
            (16_383, &[0x20, 0x3F, 0xFF]),
            ((1 << 21) - 2, &[0x3F, 0xFF, 0xFE]),
            ((1 << 21) - 1, &[0x10, 0x1F, 0xFF, 0xFF]),
            ((1 << 28) - 2, &[0x1F, 0xFF, 0xFF, 0xFE]),
            ((1 << 28) - 1, &[0x08, 0x0F, 0xFF, 0xFF, 0xFF]),
            ((1 << 56) - 2, &[0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFE]),
        ];
        for &(val, expected) in cases {
            let (buf, len) = encode_vint_size(val).expect("valid VINT size");
            assert_eq!(&buf[..len], expected, "mismatch for value {val}");
            let (decoded, decoded_len) = read_vint_size(&buf[..len]);
            assert_eq!(decoded_len, len);
            assert_eq!(decoded, Some(val), "sentinel hit for value {val}");
        }

        assert!(encode_vint_size((1 << 56) - 1).is_err());
    }

    #[test]
    fn mkv_writer_emits_valid_ebml_header_tracks_and_vfr_clusters() {
        let mut writer =
            MkvWriter::new_video(Vec::new(), 1920, 1080, MkvVideoCodec::RawBgra32, None)
                .expect("new_video");

        writer.write_frame(0, true, &[1, 2, 3, 4]).unwrap();
        writer.write_frame(33, false, &[5, 6, 7, 8]).unwrap();
        writer.write_frame(500, false, &[9, 10, 11, 12]).unwrap();
        writer.flush().unwrap();

        let bytes = writer.into_inner();
        let top = parse_elements(&bytes);
        assert_eq!(top.len(), 2);
        assert_eq!(top[0].0, ID_EBML);
        assert_eq!(top[1].0, ID_SEGMENT);
        assert!(top[1].1.is_none());

        let ebml_children = parse_elements(top[0].1.as_ref().unwrap());
        assert!(ebml_children
            .iter()
            .any(|(id, v)| *id == ID_DOC_TYPE && v.as_deref() == Some(b"matroska")));
        assert!(ebml_children
            .iter()
            .any(|(id, v)| *id == ID_DOC_TYPE_VERSION && read_uint(v.as_ref().unwrap()) == 4));

        // Locate Segment payload after EBML header + Segment ID (4) + unknown size (8).
        let (ebml_id, ebml_id_len) = read_vint_id(&bytes);
        assert_eq!(ebml_id, ID_EBML);
        let (ebml_sz, ebml_sz_len) = read_vint_size(&bytes[ebml_id_len..]);
        let seg_offset = ebml_id_len + ebml_sz_len + ebml_sz.unwrap() as usize;
        assert_eq!(&bytes[seg_offset..seg_offset + 4], &ID_SEGMENT.to_be_bytes());
        assert_eq!(&bytes[seg_offset + 4..seg_offset + 12], &EBML_UNKNOWN_SIZE);

        let mut seg_cursor = &bytes[seg_offset + 12..];

        // Segment Info
        let (info_id, id_len) = read_vint_id(seg_cursor);
        assert_eq!(info_id, ID_INFO);
        let (info_sz, sz_len) = read_vint_size(&seg_cursor[id_len..]);
        let info_end = id_len + sz_len + info_sz.unwrap() as usize;
        let info_children = parse_elements(&seg_cursor[id_len + sz_len..info_end]);
        assert!(info_children.iter().any(
            |(id, v)| *id == ID_TIMESTAMP_SCALE && read_uint(v.as_ref().unwrap()) == 1_000_000
        ));
        seg_cursor = &seg_cursor[info_end..];

        // Tracks
        let (tracks_id, id_len) = read_vint_id(seg_cursor);
        assert_eq!(tracks_id, ID_TRACKS);
        let (tracks_sz, sz_len) = read_vint_size(&seg_cursor[id_len..]);
        let tracks_end = id_len + sz_len + tracks_sz.unwrap() as usize;
        let tracks_children = parse_elements(&seg_cursor[id_len + sz_len..tracks_end]);
        assert_eq!(tracks_children.len(), 1);
        assert_eq!(tracks_children[0].0, ID_TRACK_ENTRY);
        let entry_children = parse_elements(tracks_children[0].1.as_ref().unwrap());
        assert!(entry_children
            .iter()
            .any(|(id, v)| *id == ID_TRACK_NUMBER && read_uint(v.as_ref().unwrap()) == 1));
        assert!(entry_children
            .iter()
            .any(|(id, v)| *id == ID_TRACK_UID && read_uint(v.as_ref().unwrap()) == 1));
        assert!(entry_children
            .iter()
            .any(|(id, v)| *id == ID_TRACK_TYPE && read_uint(v.as_ref().unwrap()) == 1));
        assert!(entry_children
            .iter()
            .any(|(id, v)| *id == ID_CODEC_ID && v.as_deref() == Some(b"V_MS/VFW/FOURCC")));

        let bih = entry_children
            .iter()
            .find(|(id, _)| *id == ID_CODEC_PRIVATE)
            .unwrap()
            .1
            .as_ref()
            .unwrap();
        assert_eq!(bih.len(), 40);
        assert_eq!(u32::from_le_bytes(bih[0..4].try_into().unwrap()), 40);
        assert_eq!(i32::from_le_bytes(bih[4..8].try_into().unwrap()), 1920);
        assert_eq!(i32::from_le_bytes(bih[8..12].try_into().unwrap()), -1080);
        assert_eq!(u16::from_le_bytes(bih[12..14].try_into().unwrap()), 1);
        assert_eq!(u16::from_le_bytes(bih[14..16].try_into().unwrap()), 32);
        assert_eq!(u32::from_le_bytes(bih[16..20].try_into().unwrap()), 0);
        assert_eq!(u32::from_le_bytes(bih[20..24].try_into().unwrap()), 1920 * 1080 * 4);

        let video_el = entry_children
            .iter()
            .find(|(id, _)| *id == ID_VIDEO)
            .unwrap()
            .1
            .as_ref()
            .unwrap();
        let video_children = parse_elements(video_el);
        assert!(video_children
            .iter()
            .any(|(id, v)| *id == ID_PIXEL_WIDTH && read_uint(v.as_ref().unwrap()) == 1920));
        assert!(video_children
            .iter()
            .any(|(id, v)| *id == ID_PIXEL_HEIGHT && read_uint(v.as_ref().unwrap()) == 1080));

        // Cluster + 3 SimpleBlocks
        seg_cursor = &seg_cursor[tracks_end..];
        assert_eq!(&seg_cursor[0..4], &ID_CLUSTER.to_be_bytes());
        assert_eq!(&seg_cursor[4..12], &EBML_UNKNOWN_SIZE);
        let cluster_children = parse_elements(&seg_cursor[12..]);
        assert_eq!(cluster_children.len(), 4);
        assert_eq!(cluster_children[0].0, ID_TIMESTAMP);
        assert_eq!(read_uint(cluster_children[0].1.as_ref().unwrap()), 0);

        let expected_blocks: &[(i16, u8, &[u8])] =
            &[(0, 0x80, &[1, 2, 3, 4]), (33, 0x00, &[5, 6, 7, 8]), (500, 0x00, &[9, 10, 11, 12])];
        for (idx, &(pts, flags, payload)) in expected_blocks.iter().enumerate() {
            assert_eq!(cluster_children[idx + 1].0, ID_SIMPLE_BLOCK);
            let sb = cluster_children[idx + 1].1.as_ref().unwrap();
            assert_eq!(sb[0], 0x81);
            assert_eq!(i16::from_be_bytes([sb[1], sb[2]]), pts);
            assert_eq!(sb[3], flags);
            assert_eq!(&sb[4..], payload);
        }

        // Also check H.264 codec path emits V_MPEG4/ISO/AVC + CodecPrivate.
        let avc_cfg = [0x01, 0x64, 0x00, 0x1F];
        let h264_writer =
            MkvWriter::new_video(Vec::new(), 1280, 720, MkvVideoCodec::H264, Some(&avc_cfg))
                .expect("h264 new_video");
        let h264_bytes = h264_writer.into_inner();
        assert!(h264_bytes
            .windows(b"V_MPEG4/ISO/AVC".len())
            .any(|w| w == b"V_MPEG4/ISO/AVC"));
        assert!(h264_bytes.windows(avc_cfg.len()).any(|w| w == avc_cfg));
    }

    #[test]
    fn mkv_writer_rolls_cluster_when_pts_delta_exceeds_30s_and_clamps_non_monotonic() {
        let mut writer = MkvWriter::new_video(Vec::new(), 640, 480, MkvVideoCodec::RawBgra32, None)
            .expect("new_video");

        writer.write_frame(100, true, &[1]).unwrap();
        // Non-monotonic timestamp < 100 must clamp to 100 (relative PTS 0, never negative).
        writer.write_frame(50, false, &[2]).unwrap();
        // Delta = 29_999 ms (< 30_000) stays in first cluster.
        writer.write_frame(30_099, false, &[3]).unwrap();
        // Delta = 30_000 ms (>= 30_000) rolls to second cluster starting at 30_100.
        writer.write_frame(30_100, true, &[4]).unwrap();
        // Delta = 34_900 ms (>= 30_000) rolls to third cluster starting at 65_000.
        writer.write_frame(65_000, true, &[5]).unwrap();

        let bytes = writer.into_inner();

        // Scan clusters inside the unknown-size Segment.
        let mut clusters: Vec<(u64, Vec<(i16, u8)>)> = Vec::new();
        let cluster_marker =
            [0x1F, 0x43, 0xB6, 0x75, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF];
        let mut pos = 0;
        while let Some(rel) = bytes[pos..]
            .windows(cluster_marker.len())
            .position(|w| w == cluster_marker)
        {
            let start = pos + rel + cluster_marker.len();
            let next = bytes[start..]
                .windows(cluster_marker.len())
                .position(|w| w == cluster_marker)
                .map(|d| start + d)
                .unwrap_or(bytes.len());
            let els = parse_elements(&bytes[start..next]);
            assert_eq!(els[0].0, ID_TIMESTAMP);
            let cluster_ts = read_uint(els[0].1.as_ref().unwrap());
            let blocks = els[1..]
                .iter()
                .map(|(id, data)| {
                    assert_eq!(*id, ID_SIMPLE_BLOCK);
                    let sb = data.as_ref().unwrap();
                    (i16::from_be_bytes([sb[1], sb[2]]), sb[3])
                })
                .collect();
            clusters.push((cluster_ts, blocks));
            pos = next;
        }

        assert_eq!(clusters.len(), 3);
        assert_eq!(clusters[0], (100, vec![(0, 0x80), (0, 0x00), (29_999, 0x00)]));
        assert_eq!(clusters[1], (30_100, vec![(0, 0x80)]));
        assert_eq!(clusters[2], (65_000, vec![(0, 0x80)]));
    }
}
