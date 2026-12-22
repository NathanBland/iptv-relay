//! Passive stream metadata capture from MPEG-TS data that a session already
//! holds.
//!
//! The analyzer reads the PAT and PMT, then scans the video and audio
//! elementary streams for the first H.264, H.265, or MPEG-2 sequence header and
//! an AAC ADTS header. It never opens a network connection. A caller feeds it packets from
//! an independent ring cursor of a live session.

mod hevc;

use std::time::Duration;

use bytes::Bytes;

use crate::{
    MPEG_TS_PACKET_SIZE, RingCursor, RingRead,
    probe::codec_name_for_stream_type,
    psi::{PatPmtTracker, parse_pmt_elementary_streams},
};

/// The maximum elementary stream bytes kept for each of video and audio.
const MAX_ES_BYTES: usize = 192 * 1024;
/// The bytes kept from a full video buffer, so an SPS that starts at the
/// end of the old data is still complete with the new data.
const SPS_CARRY_BYTES: usize = 1_024;
/// The bytes of one ADTS header without its checksum.
const ADTS_HEADER_BYTES: usize = 7;
/// The maximum packets one ring read returns during sampling.
const SAMPLE_READ_PACKETS: usize = 128;

/// Stream metadata that the analyzer measured from transport stream data.
///
/// Each field is `None` when the data did not contain it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StreamMetadata {
    pub video_codec: Option<String>,
    pub video_width: Option<u32>,
    pub video_height: Option<u32>,
    pub video_fps: Option<f64>,
    /// The luma bit depth. Only H.265 video supplies this value.
    pub video_bit_depth: Option<u8>,
    pub audio_codec: Option<String>,
    pub audio_channels: Option<u8>,
    pub audio_sample_rate: Option<u32>,
}

impl StreamMetadata {
    /// Returns true when the video size and the audio codec are known.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.video_width.is_some() && self.video_height.is_some() && self.audio_codec.is_some()
    }

    /// Returns true when the metadata has at least a video codec.
    #[must_use]
    pub fn has_video(&self) -> bool {
        self.video_codec.is_some()
    }
}

/// Incremental analyzer for MPEG-TS packets.
#[derive(Debug, Default)]
pub struct PassiveStreamAnalyzer {
    tracker: PatPmtTracker,
    sequence: u64,
    video_pid: Option<u16>,
    audio_pid: Option<u16>,
    video_type: Option<u8>,
    audio_type: Option<u8>,
    video_es: Vec<u8>,
    /// The position of the header search in `video_es`.
    video_scan: UnitScan,
    audio_es: Vec<u8>,
    metadata: StreamMetadata,
}

impl PassiveStreamAnalyzer {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds whole 188-byte packets. Bytes that do not fill a packet are
    /// ignored.
    pub fn push(&mut self, bytes: &[u8]) {
        for packet in bytes.chunks_exact(MPEG_TS_PACKET_SIZE) {
            self.sequence += 1;
            self.observe_packet(packet);
        }
    }

    /// Returns the metadata measured so far.
    #[must_use]
    pub fn metadata(&self) -> &StreamMetadata {
        &self.metadata
    }

    /// Returns true when no more data can improve the result.
    ///
    /// For AAC audio the analyzer also waits for an ADTS header, so the
    /// sample rate and the channel count are known.
    #[must_use]
    pub fn is_done(&self) -> bool {
        self.metadata.is_complete()
            && (self.audio_type != Some(0x0f) || self.metadata.audio_sample_rate.is_some())
    }

    /// Returns true when the data gives all values that a slate copies.
    ///
    /// The size of a video codec without a header parser stays unknown, so the
    /// function does not wait for it. A program can have no video or no audio.
    #[must_use]
    pub fn knows_slate_format(&self) -> bool {
        let video_known = match self.video_type {
            Some(0x01 | 0x02 | 0x1b | 0x24) => self.metadata.video_width.is_some(),
            Some(_) => true,
            None => self.audio_type.is_some(),
        };
        video_known && (self.audio_type != Some(0x0f) || self.metadata.audio_sample_rate.is_some())
    }

    fn observe_packet(&mut self, packet: &[u8]) {
        if packet[0] != 0x47 {
            return;
        }
        if self.tracker.observe(packet, self.sequence).is_some() {
            self.apply_pmt();
        }
        let pid = (u16::from(packet[1] & 0x1f) << 8) | u16::from(packet[2]);
        let is_video = Some(pid) == self.video_pid;
        let is_audio = Some(pid) == self.audio_pid;
        if !is_video && !is_audio {
            return;
        }
        let Some(payload) = packet_payload(packet) else {
            return;
        };
        if is_video && self.metadata.video_width.is_none() {
            // The SPS comes with a keyframe, which can be seconds of video
            // after the sample starts. Keep only the newest bytes, so the
            // buffer stays bounded and still holds the next SPS.
            if self.video_es.len() + payload.len() > MAX_ES_BYTES {
                let keep = SPS_CARRY_BYTES.min(self.video_es.len());
                let removed = self.video_es.len() - keep;
                self.video_es.drain(..removed);
                self.video_scan.shift(removed);
            }
            self.video_es.extend_from_slice(payload);
            let info = self.video_type.and_then(|stream_type| {
                find_sequence(stream_type, &self.video_es, &mut self.video_scan)
            });
            if let Some(sps) = info {
                self.metadata.video_width = Some(sps.width);
                self.metadata.video_height = Some(sps.height);
                self.metadata.video_fps = sps.fps;
                self.metadata.video_bit_depth = sps.bit_depth;
                self.video_es = Vec::new();
            }
        }
        if is_audio
            && self.metadata.audio_sample_rate.is_none()
            && self.audio_es.len() < MAX_ES_BYTES
        {
            self.audio_es.extend_from_slice(payload);
            if matches!(self.audio_type, Some(0x0f))
                && let Some((rate, channels)) = find_adts_header(&self.audio_es)
            {
                self.metadata.audio_sample_rate = Some(rate);
                self.metadata.audio_channels = Some(channels);
                self.audio_es = Vec::new();
            } else if matches!(self.audio_type, Some(0x0f)) {
                // Keep only the bytes that can start a header with new data.
                let searched = self.audio_es.len().saturating_sub(ADTS_HEADER_BYTES - 1);
                self.audio_es.drain(..searched);
            }
        }
    }

    fn apply_pmt(&mut self) {
        let Some((section, program)) = self.tracker.completed_pmt() else {
            return;
        };
        let Some(streams) = parse_pmt_elementary_streams(section, program) else {
            return;
        };
        let mut video = None;
        let mut audio = None;
        for entry in &streams {
            match entry.stream_type {
                0x01 | 0x02 | 0x10 | 0x1b | 0x24 => {
                    video.get_or_insert((entry.pid, entry.stream_type));
                }
                0x03 | 0x04 | 0x0f | 0x11 | 0x80 | 0x81 | 0x82 | 0x83 | 0x84 | 0x87 => {
                    let codec = codec_name_for_stream_type(entry.stream_type);
                    audio.get_or_insert((entry.pid, entry.stream_type, codec));
                }
                0x06 if entry.dvb_audio.is_some() => {
                    audio.get_or_insert((entry.pid, entry.stream_type, entry.dvb_audio));
                }
                _ => {}
            }
        }
        if let Some((pid, stream_type)) = video
            && (self.video_pid, self.video_type) != (Some(pid), Some(stream_type))
        {
            self.video_pid = Some(pid);
            self.video_type = Some(stream_type);
            self.video_es.clear();
            self.video_scan = UnitScan::default();
            self.metadata.video_codec = codec_name_for_stream_type(stream_type).map(str::to_owned);
            self.metadata.video_width = None;
            self.metadata.video_height = None;
            self.metadata.video_fps = None;
            self.metadata.video_bit_depth = None;
        }
        if let Some((pid, stream_type, codec)) = audio
            && (
                self.audio_pid,
                self.audio_type,
                self.metadata.audio_codec.as_deref(),
            ) != (Some(pid), Some(stream_type), codec)
        {
            self.audio_pid = Some(pid);
            self.audio_type = Some(stream_type);
            self.audio_es.clear();
            self.metadata.audio_codec = codec.map(str::to_owned);
            self.metadata.audio_sample_rate = None;
            self.metadata.audio_channels = None;
        }
    }
}

/// Reads packets from an independent ring cursor until the metadata is
/// complete or the time limit ends.
///
/// The function reads from the shared ring buffer only. It opens no provider
/// connection and does not change the state of the live session.
pub async fn sample_cursor_metadata(
    mut cursor: RingCursor,
    max_duration: Duration,
) -> Option<StreamMetadata> {
    let mut analyzer = PassiveStreamAnalyzer::new();
    let deadline = tokio::time::Instant::now() + max_duration;
    loop {
        match tokio::time::timeout_at(deadline, cursor.next(SAMPLE_READ_PACKETS)).await {
            Ok(Ok(RingRead::Packets { bytes, .. })) => {
                let bytes: Bytes = bytes;
                analyzer.push(&bytes);
                if analyzer.is_done() {
                    break;
                }
            }
            Ok(Ok(_)) => {}
            Ok(Err(_)) | Err(_) => break,
        }
    }
    let metadata = analyzer.metadata().clone();
    metadata.has_video().then_some(metadata)
}

/// Returns the payload slice of one transport packet.
fn packet_payload(packet: &[u8]) -> Option<&[u8]> {
    let adaptation_control = (packet[3] >> 4) & 0x03;
    let offset = match adaptation_control {
        1 => 4,
        3 => 5 + usize::from(packet[4]),
        _ => return None,
    };
    packet.get(offset..)
}

#[derive(Debug)]
struct SpsInfo {
    width: u32,
    height: u32,
    fps: Option<f64>,
    bit_depth: Option<u8>,
}

/// The position of a start code search in a buffer that grows.
#[derive(Debug, Default)]
struct UnitScan {
    /// The first byte of the unit that has no end yet.
    start: Option<usize>,
    /// The first byte that the search did not examine.
    index: usize,
}

impl UnitScan {
    /// Moves the position after `removed` bytes left the start of the buffer.
    fn shift(&mut self, removed: usize) {
        self.start = self.start.and_then(|start| start.checked_sub(removed));
        self.index = self.index.saturating_sub(removed);
    }
}

/// Finds the first valid sequence header of a video elementary stream. The
/// search continues from `scan`, so it examines only new data.
fn find_sequence(stream_type: u8, data: &[u8], scan: &mut UnitScan) -> Option<SpsInfo> {
    match stream_type {
        0x01 | 0x02 => find_unit(data, scan, |unit| {
            (unit[0] == 0xb3).then(|| parse_mpeg2_sequence(&unit[1..]))?
        }),
        0x1b => find_unit(data, scan, |unit| {
            (unit[0] & 0x1f == 7).then(|| parse_sps(&unescape(&unit[1..])))?
        }),
        0x24 => find_unit(data, scan, |unit| {
            let payload = unit.get(2..)?;
            ((unit[0] >> 1) & 0x3f == 33).then(|| hevc::parse_hevc_sps(&unescape(payload)))?
        }),
        _ => None,
    }
}

/// Gives each complete unit that follows a start code to `parse` and returns
/// the first result. A unit that reaches the end of the buffer can be partial,
/// so the function ignores it.
fn find_unit<T>(data: &[u8], scan: &mut UnitScan, parse: impl Fn(&[u8]) -> Option<T>) -> Option<T> {
    let UnitScan { start, index } = scan;
    while *index + 2 < data.len() {
        let at = *index;
        *index += 1;
        if data[at] != 0 || data[at + 1] != 0 || data[at + 2] > 1 {
            continue;
        }
        if let Some(begin) = start.take()
            && begin < at
            && let Some(result) = parse(&data[begin..at])
        {
            return Some(result);
        }
        if data[at + 2] == 1 {
            *start = Some(at + 3);
            *index = at + 3;
        }
    }
    None
}

/// Parses an MPEG-1 or MPEG-2 sequence header that follows the start code.
fn parse_mpeg2_sequence(data: &[u8]) -> Option<SpsInfo> {
    const RATES: [f64; 8] = [23.98, 24.0, 25.0, 29.97, 30.0, 50.0, 59.94, 60.0];
    let mut reader = BitReader::new(data);
    let width = reader.bits(12)?;
    let height = reader.bits(12)?;
    reader.bits(4)?; // aspect ratio
    let rate = usize::try_from(reader.bits(4)?).ok()?;
    if width == 0 || height == 0 {
        return None;
    }
    Some(SpsInfo {
        width,
        height,
        fps: rate
            .checked_sub(1)
            .and_then(|index| RATES.get(index))
            .copied(),
        bit_depth: None,
    })
}

/// Removes emulation prevention bytes from a NAL payload.
fn unescape(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut zeros = 0;
    for &byte in data {
        if zeros >= 2 && byte == 3 {
            zeros = 0;
            continue;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        out.push(byte);
    }
    out
}

struct BitReader<'a> {
    data: &'a [u8],
    position: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, position: 0 }
    }

    fn bit(&mut self) -> Option<u32> {
        let byte = *self.data.get(self.position / 8)?;
        let bit = (byte >> (7 - (self.position % 8))) & 1;
        self.position += 1;
        Some(u32::from(bit))
    }

    fn bits(&mut self, count: u32) -> Option<u32> {
        let mut value = 0_u32;
        for _ in 0..count {
            value = (value << 1) | self.bit()?;
        }
        Some(value)
    }

    fn skip(&mut self, count: usize) {
        self.position += count;
    }

    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        let rest = self.bits(zeros)?;
        Some((1_u32 << zeros) - 1 + rest)
    }

    fn se(&mut self) -> Option<i32> {
        let value = self.ue()?;
        let magnitude = i32::try_from(value.div_ceil(2)).ok()?;
        Some(if value % 2 == 1 {
            magnitude
        } else {
            -magnitude
        })
    }

    fn skip_scaling_list(&mut self, size: usize) -> Option<()> {
        let mut last = 8_i32;
        let mut next = 8_i32;
        for _ in 0..size {
            if next != 0 {
                next = (last + self.se()? + 256).rem_euclid(256);
            }
            if next != 0 {
                last = next;
            }
        }
        Some(())
    }
}

/// Parses an unescaped H.264 SPS payload that follows the NAL header byte.
fn parse_sps(rbsp: &[u8]) -> Option<SpsInfo> {
    let mut reader = BitReader::new(rbsp);
    let profile = reader.bits(8)?;
    reader.bits(16)?; // constraint flags and level
    reader.ue()?; // sps id
    let mut chroma_format = 1;
    if matches!(
        profile,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        chroma_format = reader.ue()?;
        if chroma_format == 3 {
            reader.bit()?;
        }
        reader.ue()?;
        reader.ue()?;
        reader.bit()?;
        if reader.bit()? == 1 {
            let lists = if chroma_format == 3 { 12 } else { 8 };
            for index in 0..lists {
                if reader.bit()? == 1 {
                    reader.skip_scaling_list(if index < 6 { 16 } else { 64 })?;
                }
            }
        }
    }
    reader.ue()?; // log2_max_frame_num_minus4
    match reader.ue()? {
        0 => {
            reader.ue()?;
        }
        1 => {
            reader.bit()?;
            reader.se()?;
            reader.se()?;
            for _ in 0..reader.ue()? {
                reader.se()?;
            }
        }
        _ => {}
    }
    reader.ue()?; // max_num_ref_frames
    reader.bit()?; // gaps_in_frame_num_value_allowed_flag
    let width_mbs = reader.ue()?.checked_add(1)?;
    let height_map_units = reader.ue()?.checked_add(1)?;
    let frame_mbs_only = reader.bit()?;
    if frame_mbs_only == 0 {
        reader.bit()?;
    }
    reader.bit()?; // direct_8x8_inference_flag
    let (mut crop_left, mut crop_right, mut crop_top, mut crop_bottom) = (0, 0, 0, 0);
    if reader.bit()? == 1 {
        crop_left = reader.ue()?;
        crop_right = reader.ue()?;
        crop_top = reader.ue()?;
        crop_bottom = reader.ue()?;
    }
    let (unit_x, unit_y) = match chroma_format {
        0 | 3 => (1, 2 - frame_mbs_only),
        _ => (2, 2 * (2 - frame_mbs_only)),
    };
    let width = (width_mbs * 16).checked_sub((crop_left + crop_right) * unit_x)?;
    let height = ((2 - frame_mbs_only) * height_map_units * 16)
        .checked_sub((crop_top + crop_bottom) * unit_y)?;
    if width == 0 || height == 0 || width > 16_384 || height > 16_384 {
        return None;
    }
    let fps = parse_vui_fps(&mut reader);
    Some(SpsInfo {
        width,
        height,
        fps,
        bit_depth: None,
    })
}

/// Reads the VUI timing fields. Returns `None` when the VUI is absent or
/// truncated.
fn parse_vui_fps(reader: &mut BitReader<'_>) -> Option<f64> {
    if reader.bit()? == 0 {
        return None;
    }
    if reader.bit()? == 1 && reader.bits(8)? == 255 {
        reader.bits(32)?;
    }
    if reader.bit()? == 1 {
        reader.bit()?;
    }
    if reader.bit()? == 1 {
        reader.bits(4)?;
        if reader.bit()? == 1 {
            reader.bits(24)?;
        }
    }
    if reader.bit()? == 1 {
        reader.ue()?;
        reader.ue()?;
    }
    if reader.bit()? == 0 {
        return None;
    }
    let units = reader.bits(32)?;
    let scale = reader.bits(32)?;
    rounded_frame_rate(f64::from(scale) / (2.0 * f64::from(units)))
}

/// Returns a plausible frame rate with two decimal digits. Missing timing data
/// gives a value that is not finite, which is not in the range.
fn rounded_frame_rate(fps: f64) -> Option<f64> {
    (1.0..=240.0)
        .contains(&fps)
        .then(|| (fps * 100.0).round() / 100.0)
}

/// Finds the first ADTS header and returns the sample rate and channel count.
fn find_adts_header(data: &[u8]) -> Option<(u32, u8)> {
    const RATES: [u32; 13] = [
        96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025,
        8_000, 7_350,
    ];
    for window in data.windows(ADTS_HEADER_BYTES) {
        if window[0] == 0xff && window[1] & 0xf6 == 0xf0 {
            let rate_index = usize::from((window[2] >> 2) & 0x0f);
            let channel_config = ((window[2] & 1) << 2) | (window[3] >> 6);
            let frame_length = (usize::from(window[3] & 3) << 11)
                | (usize::from(window[4]) << 3)
                | usize::from(window[5] >> 5);
            if let Some(&rate) = RATES.get(rate_index)
                && frame_length >= 7
                && (1..=7).contains(&channel_config)
            {
                let channels = if channel_config == 7 {
                    8
                } else {
                    channel_config
                };
                return Some((rate, channels));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &[u8] = include_bytes!("../../../tests/fixtures/ts/h264_720p_aac.ts");

    #[test]
    fn fixture_yields_720p_h264_and_aac_values() {
        let mut analyzer = PassiveStreamAnalyzer::new();
        analyzer.push(FIXTURE);
        let metadata = analyzer.metadata();
        assert_eq!(metadata.video_codec.as_deref(), Some("h264"));
        assert_eq!(metadata.video_width, Some(1280));
        assert_eq!(metadata.video_height, Some(720));
        assert_eq!(metadata.video_fps, Some(29.97));
        assert_eq!(metadata.audio_codec.as_deref(), Some("aac"));
        assert_eq!(metadata.audio_channels, Some(2));
        assert_eq!(metadata.audio_sample_rate, Some(48_000));
        assert!(analyzer.is_done());
    }

    #[test]
    fn hevc_fixture_yields_10_bit_values() {
        let mut analyzer = PassiveStreamAnalyzer::new();
        analyzer.push(include_bytes!(
            "../../../tests/fixtures/ts/hevc_main10_1080p_aac.ts"
        ));
        let metadata = analyzer.metadata();
        assert_eq!(metadata.video_codec.as_deref(), Some("h265"));
        assert_eq!(metadata.video_width, Some(1_920));
        assert_eq!(metadata.video_height, Some(1_080));
        assert_eq!(metadata.video_fps, Some(59.94));
        assert_eq!(metadata.video_bit_depth, Some(10));
        assert_eq!(metadata.audio_sample_rate, Some(48_000));
        assert!(analyzer.is_done());
    }

    #[test]
    fn mpeg2_sequence_header_gives_the_size_and_rate() {
        let data = [
            0, 0, 1, 0xb3, 0x2d, 0x01, 0xe0, 0x34, 0xff, 0xff, 0, 0, 1, 0xb8, 0,
        ];
        let sequence = find_sequence(0x02, &data, &mut UnitScan::default()).unwrap();
        assert_eq!((sequence.width, sequence.height), (720, 480));
        assert_eq!(sequence.fps, Some(29.97));
        // The end of the data can cut the header, so it does not count.
        assert!(find_sequence(0x02, &data[..10], &mut UnitScan::default()).is_none());
        assert!(find_sequence(0x10, &data, &mut UnitScan::default()).is_none());
        assert!(parse_mpeg2_sequence(&[0, 0, 0, 0x14]).is_none());
    }

    #[test]
    fn header_search_continues_after_the_old_data() {
        let data = [
            0, 0, 1, 0xb3, 0x2d, 0x01, 0xe0, 0x34, 0xff, 0xff, 0, 0, 1, 0xb8, 0,
        ];
        // One byte at a time gives the same result, and no byte is read again.
        let mut scan = UnitScan::default();
        let mut found = None;
        for end in 1..=data.len() {
            assert!(found.is_none());
            let first = scan.index;
            found = find_sequence(0x02, &data[..end], &mut scan);
            assert!(scan.index >= first);
            assert!(found.is_some() || scan.index + 2 >= end);
            if end >= 13 {
                break;
            }
        }
        assert_eq!(found.map(|sequence| sequence.width), Some(720));
        // The search does not examine data before its position.
        let mut scan = UnitScan {
            start: None,
            index: 10,
        };
        assert!(find_sequence(0x02, &data, &mut scan).is_none());

        // The search keeps its position when old data leaves the buffer.
        let mut scan = UnitScan::default();
        let mut video = vec![0xab; 100];
        video.extend_from_slice(&data[..10]);
        assert!(find_sequence(0x02, &video, &mut scan).is_none());
        video.drain(..90);
        scan.shift(90);
        video.extend_from_slice(&data[10..]);
        assert!(find_sequence(0x02, &video, &mut scan).is_some());
        // A unit whose start left the buffer does not count.
        let mut scan = UnitScan {
            start: Some(5),
            index: 20,
        };
        scan.shift(10);
        assert_eq!((scan.start, scan.index), (None, 10));
    }

    #[test]
    fn unreadable_audio_keeps_only_a_partial_header() {
        let mut analyzer = PassiveStreamAnalyzer {
            audio_pid: Some(0x101),
            audio_type: Some(0x0f),
            ..PassiveStreamAnalyzer::default()
        };
        let mut packet = [0xab_u8; MPEG_TS_PACKET_SIZE];
        packet[..4].copy_from_slice(&[0x47, 0x01, 0x01, 0x10]);
        // A header that starts at the end of one packet ends in the next one.
        packet[MPEG_TS_PACKET_SIZE - 3..].copy_from_slice(&[0xff, 0xf1, 0x4c]);
        analyzer.push(&packet);
        assert_eq!(analyzer.audio_es.len(), ADTS_HEADER_BYTES - 1);
        packet[4..8].copy_from_slice(&[0x80, 0x10, 0x00, 0x1f]);
        analyzer.push(&packet);
        assert_eq!(analyzer.metadata().audio_sample_rate, Some(48_000));
        assert_eq!(analyzer.metadata().audio_channels, Some(2));
    }

    #[test]
    fn sps_is_found_after_more_video_than_the_buffer_holds() {
        // A sample can start just after a keyframe. Much video then comes
        // before the next SPS.
        let packets: Vec<&[u8]> = FIXTURE.chunks_exact(MPEG_TS_PACKET_SIZE).collect();
        let mut analyzer = PassiveStreamAnalyzer::new();
        let mut next = 0;
        while analyzer.video_pid.is_none() {
            analyzer.push(packets[next]);
            next += 1;
        }
        let pid = analyzer.video_pid.unwrap();
        let mut filler = [0xab_u8; MPEG_TS_PACKET_SIZE];
        filler[0] = 0x47;
        filler[1] = u8::try_from(pid >> 8).unwrap() & 0x1f;
        filler[2] = u8::try_from(pid & 0xff).unwrap();
        filler[3] = 0x10;
        for _ in 0..(MAX_ES_BYTES / 184 + 100) {
            analyzer.push(&filler);
        }
        for packet in &packets[next..] {
            analyzer.push(packet);
        }
        assert_eq!(analyzer.metadata().video_width, Some(1280));
        assert_eq!(analyzer.metadata().video_height, Some(720));
        assert!(analyzer.is_done());
    }

    #[test]
    fn fixture_fed_in_small_odd_chunks_gives_the_same_values() {
        let mut analyzer = PassiveStreamAnalyzer::new();
        for chunk in FIXTURE.chunks(MPEG_TS_PACKET_SIZE * 3) {
            analyzer.push(chunk);
        }
        assert_eq!(analyzer.metadata().video_width, Some(1280));
        assert_eq!(analyzer.metadata().video_height, Some(720));
    }

    #[test]
    fn empty_and_garbage_input_yield_no_metadata() {
        let mut analyzer = PassiveStreamAnalyzer::new();
        analyzer.push(&[]);
        analyzer.push(&[0xaa; MPEG_TS_PACKET_SIZE * 4]);
        assert_eq!(analyzer.metadata(), &StreamMetadata::default());
        assert!(!analyzer.is_done());
    }

    fn ue(push: &mut impl FnMut(u32, u32), value: u32) {
        let coded = value + 1;
        let length = 32 - coded.leading_zeros();
        push(0, length - 1);
        push(coded, length);
    }

    #[test]
    fn sps_with_cropping_reports_1080p() {
        // Baseline-profile style SPS for 1920x1088 with 8 rows cropped.
        let mut bits: Vec<u8> = Vec::new();
        let mut push = |value: u32, count: u32| {
            for shift in (0..count).rev() {
                bits.push(u8::try_from((value >> shift) & 1).unwrap());
            }
        };
        push(66, 8);
        push(0, 8);
        push(40, 8);
        ue(&mut push, 0); // sps id
        ue(&mut push, 0); // log2_max_frame_num
        ue(&mut push, 2); // poc type 2
        ue(&mut push, 1); // max refs
        push(0, 1);
        ue(&mut push, 119); // 120 macroblocks wide
        ue(&mut push, 67); // 68 macroblocks high
        push(1, 1); // frame_mbs_only
        push(1, 1); // direct 8x8
        push(1, 1); // cropping
        ue(&mut push, 0);
        ue(&mut push, 0);
        ue(&mut push, 0);
        ue(&mut push, 4); // bottom crop 4 * 2 = 8 rows
        push(0, 1); // no VUI
        while !bits.len().is_multiple_of(8) {
            bits.push(0);
        }
        let bytes: Vec<u8> = bits
            .chunks(8)
            .map(|byte| byte.iter().fold(0_u8, |acc, bit| (acc << 1) | bit))
            .collect();
        let info = parse_sps(&bytes).expect("SPS parses");
        assert_eq!((info.width, info.height), (1920, 1080));
        assert_eq!(info.fps, None);
    }
}
