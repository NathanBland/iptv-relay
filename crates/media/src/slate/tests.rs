#![allow(clippy::cast_possible_truncation)]

use std::collections::HashMap;

use super::*;
use crate::{SessionInputAdapter, psi::test_support::psi_packet as input_psi_packet};

// ---------------------------------------------------------------------------
// Synthetic MPEG-TS input
// ---------------------------------------------------------------------------

const INPUT_PMT_PID: u16 = 0x200;
const FRAME_TICKS: u64 = 3_003;

#[derive(Clone, Copy)]
#[allow(clippy::struct_field_names)]
struct InputLayout {
    video_pid: Option<u16>,
    audio_pid: u16,
    pcr_pid: u16,
}

/// The stream type of H.264 video.
const H264: u8 = 0x1b;
/// The stream type of H.265 video.
const H265: u8 = 0x24;

const LAYOUT_A: InputLayout = InputLayout {
    video_pid: Some(0x300),
    audio_pid: 0x301,
    pcr_pid: 0x300,
};

const LAYOUT_B: InputLayout = InputLayout {
    video_pid: Some(0x411),
    audio_pid: 0x412,
    pcr_pid: 0x411,
};

fn input_pat() -> [u8; MPEG_TS_PACKET_SIZE] {
    let mut section = vec![
        0x00,
        0xb0,
        0x0d,
        0x00,
        0x07,
        0xc1,
        0x00,
        0x00,
        0x00,
        0x01,
        0xe0 | (INPUT_PMT_PID >> 8) as u8,
        (INPUT_PMT_PID & 0xff) as u8,
    ];
    append_crc(&mut section);
    input_psi_packet(PAT_PID, &section, 0, 0)
}

fn input_pmt(layout: InputLayout) -> [u8; MPEG_TS_PACKET_SIZE] {
    input_pmt_with_video(layout, H264)
}

fn input_pmt_with_video(layout: InputLayout, video_type: u8) -> [u8; MPEG_TS_PACKET_SIZE] {
    input_pmt_with(layout, video_type, 0x0f, &[])
}

/// Builds a program map with one audio stream that has extra descriptors.
fn input_pmt_with(
    layout: InputLayout,
    video_type: u8,
    audio_type: u8,
    audio_descriptors: &[u8],
) -> [u8; MPEG_TS_PACKET_SIZE] {
    let mut streams = Vec::new();
    if let Some(video) = layout.video_pid {
        streams.push((video_type, video, Vec::new()));
    }
    // An ISO 639 language descriptor on the audio stream.
    let mut descriptors = vec![0x0a, 0x04, b'e', b'n', b'g', 0x00];
    descriptors.extend_from_slice(audio_descriptors);
    streams.push((audio_type, layout.audio_pid, descriptors));
    // A subtitle stream that the muxer drops.
    streams.push((0x06, 0x0777, vec![0x59, 0x00]));
    let mut section = vec![
        0x02,
        0xb0,
        0x00,
        0x00,
        0x01,
        0xc1,
        0x00,
        0x00,
        0xe0 | (layout.pcr_pid >> 8) as u8,
        (layout.pcr_pid & 0xff) as u8,
        0xf0,
        0x00,
    ];
    for (stream_type, pid, descriptors) in streams {
        section.extend_from_slice(&[
            stream_type,
            0xe0 | (pid >> 8) as u8,
            (pid & 0xff) as u8,
            0xf0,
            descriptors.len() as u8,
        ]);
        section.extend_from_slice(&descriptors);
    }
    let length = section.len() - 3 + 4;
    section[1] |= (length >> 8) as u8;
    section[2] = (length & 0xff) as u8;
    append_crc(&mut section);
    input_psi_packet(INPUT_PMT_PID, &section, 0, 0)
}

fn encode_timestamp(prefix: u8, value: u64) -> [u8; 5] {
    let mut bytes = [prefix << 4, 0, 0, 0, 0];
    write_timestamp(&mut bytes, value);
    bytes[0] = (bytes[0] & 0x0f) | (prefix << 4);
    bytes
}

/// Builds one packet with an optional PCR, optional random access flag, and a
/// payload. Adaptation stuffing fills the packet.
fn ts_packet(
    pid: u16,
    start: bool,
    counter: u8,
    pcr: Option<u64>,
    random_access: bool,
    payload: &[u8],
) -> [u8; MPEG_TS_PACKET_SIZE] {
    let mut packet = [0xff_u8; MPEG_TS_PACKET_SIZE];
    packet[0] = 0x47;
    packet[1] = (if start { 0x40 } else { 0 }) | (pid >> 8) as u8;
    packet[2] = (pid & 0xff) as u8;
    let adaptation_length = MPEG_TS_PACKET_SIZE - 5 - payload.len();
    packet[3] = 0x30 | (counter & 0x0f);
    packet[4] = adaptation_length as u8;
    if adaptation_length > 0 {
        packet[5] = (if random_access { 0x40 } else { 0 }) | if pcr.is_some() { 0x10 } else { 0 };
        if let Some(pcr) = pcr {
            packet[6] = (pcr >> 25) as u8;
            packet[7] = (pcr >> 17) as u8;
            packet[8] = (pcr >> 9) as u8;
            packet[9] = (pcr >> 1) as u8;
            packet[10] = (((pcr & 1) as u8) << 7) | 0x7e;
            packet[11] = 0;
        }
    }
    packet[5 + adaptation_length..].copy_from_slice(payload);
    packet
}

fn video_pes(pts: u64, dts: u64, keyframe: bool) -> Vec<u8> {
    let mut pes = vec![0x00, 0x00, 0x01, 0xe0, 0x00, 0x00, 0x80, 0xc0, 0x0a];
    pes.extend_from_slice(&encode_timestamp(0x3, pts));
    pes.extend_from_slice(&encode_timestamp(0x1, dts));
    let nal = if keyframe { 0x65 } else { 0x41 };
    pes.extend_from_slice(&[
        0x00, 0x00, 0x00, 0x01, 0x09, 0xf0, 0x00, 0x00, 0x01, nal, 0x88,
    ]);
    pes
}

fn audio_pes(pts: u64) -> Vec<u8> {
    let mut pes = vec![0x00, 0x00, 0x01, 0xc0, 0x00, 0x00, 0x80, 0x80, 0x05];
    pes.extend_from_slice(&encode_timestamp(0x2, pts));
    pes.extend_from_slice(&[0xff, 0xf1, 0x50, 0x80]);
    pes
}

/// Builds `frames` frames of synthetic program data. Frame `i` has PCR
/// `base + i * 3003`, video DTS at the PCR, and PTS 0.1 s later. A PAT and
/// PMT start each group of `gop` frames, and the first frame of each group is
/// a keyframe. `skip` frames at the start are not keyframes.
fn program(layout: InputLayout, base: u64, frames: u64, gop: u64, skip: u64) -> Vec<u8> {
    program_with_audio_lead(layout, base, frames, gop, skip, 0)
}

/// Like [`program`], but each audio PES has a PTS `audio_lead` ticks before
/// the video PTS of the same frame. Live muxers send audio ahead of video in
/// this way.
fn program_with_audio_lead(
    layout: InputLayout,
    base: u64,
    frames: u64,
    gop: u64,
    skip: u64,
    audio_lead: u64,
) -> Vec<u8> {
    let mut out = Vec::new();
    let mut counters: HashMap<u16, u8> = HashMap::new();
    let mut next_cc = |pid: u16| {
        let counter = counters.entry(pid).or_insert(0);
        let value = *counter;
        *counter = (*counter + 1) & 0x0f;
        value
    };
    for frame in 0..frames {
        let dts = (base + frame * FRAME_TICKS) & TIMESTAMP_MASK;
        let pts = (dts + 9_000) & TIMESTAMP_MASK;
        let keyframe = frame >= skip && (frame - skip).is_multiple_of(gop);
        if frame.is_multiple_of(gop) {
            out.extend_from_slice(&input_pat());
            out.extend_from_slice(&input_pmt(layout));
        }
        if let Some(video) = layout.video_pid {
            let pcr = (layout.pcr_pid == video).then_some(dts);
            out.extend_from_slice(&ts_packet(
                video,
                true,
                next_cc(video),
                pcr,
                false,
                &video_pes(pts, dts, keyframe),
            ));
            out.extend_from_slice(&ts_packet(
                video,
                false,
                next_cc(video),
                None,
                false,
                &[0xaa; 100],
            ));
        }
        let pcr = (layout.pcr_pid == layout.audio_pid).then_some(dts);
        out.extend_from_slice(&ts_packet(
            layout.audio_pid,
            true,
            next_cc(layout.audio_pid),
            pcr,
            false,
            &audio_pes(pts.wrapping_sub(audio_lead) & TIMESTAMP_MASK),
        ));
        // A packet of the dropped subtitle stream.
        out.extend_from_slice(&ts_packet(0x0777, true, 0, None, false, &[0x20; 20]));
    }
    out
}

// ---------------------------------------------------------------------------
// Output inspection
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct OutPacket {
    pid: u16,
    start: bool,
    counter: u8,
    has_payload: bool,
    discontinuity: bool,
    pcr: Option<u64>,
    pts: Option<u64>,
    dts: Option<u64>,
}

fn parse_output(bytes: &[u8]) -> Vec<OutPacket> {
    assert_eq!(bytes.len() % MPEG_TS_PACKET_SIZE, 0);
    bytes
        .chunks_exact(MPEG_TS_PACKET_SIZE)
        .map(|packet| {
            assert_eq!(packet[0], 0x47);
            let afc = (packet[3] >> 4) & 0x03;
            let discontinuity = afc & 0x02 != 0 && packet[4] > 0 && packet[5] & 0x80 != 0;
            let (pts, dts) = match pes_header(packet) {
                Some((start, _)) if payload_unit_start(packet) => {
                    let flags = packet[start + 7] >> 6;
                    let pts = (flags & 0x02 != 0).then(|| read_timestamp(&packet[start + 9..]));
                    let dts = (flags == 0x03).then(|| read_timestamp(&packet[start + 14..]));
                    (pts, dts)
                }
                _ => (None, None),
            };
            OutPacket {
                pid: packet_pid(packet),
                start: payload_unit_start(packet),
                counter: packet[3] & 0x0f,
                has_payload: afc & 0x01 != 0,
                discontinuity,
                pcr: read_pcr_base(packet),
                pts,
                dts,
            }
        })
        .collect()
}

/// Returns the PSI section in a PAT or PMT packet.
fn section_of(packet: &[u8]) -> &[u8] {
    let pointer = usize::from(packet[4]);
    let section = &packet[5 + pointer..];
    let length = ((usize::from(section[1]) & 0x0f) << 8) | usize::from(section[2]);
    &section[..3 + length]
}

fn packets_of(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    bytes.chunks_exact(MPEG_TS_PACKET_SIZE)
}

/// Asserts that values increase, with 33-bit wrap.
fn assert_increasing(label: &str, values: &[u64]) {
    for pair in values.windows(2) {
        let step = pair[1].wrapping_sub(pair[0]) & TIMESTAMP_MASK;
        assert!(
            step > 0 && step < TIMESTAMP_HALF_RANGE,
            "{label} does not increase: {} then {}",
            pair[0],
            pair[1]
        );
    }
}

fn assert_continuity(packets: &[OutPacket]) {
    let mut last: HashMap<u16, u8> = HashMap::new();
    for packet in packets {
        if packet.pid == NULL_PID {
            continue;
        }
        if let Some(previous) = last.get(&packet.pid) {
            let expected = if packet.has_payload {
                (previous + 1) & 0x0f
            } else {
                *previous
            };
            assert_eq!(
                packet.counter, expected,
                "continuity counter gap on PID {:#x}",
                packet.pid
            );
        }
        last.insert(packet.pid, packet.counter);
    }
}

fn splice(first: &[u8], second: &[u8]) -> (SpliceMuxer, BytesMut, usize) {
    let mut muxer = SpliceMuxer::new();
    let mut out = BytesMut::new();
    muxer.begin_pending();
    assert!(muxer.push_pending(first, &mut out));
    let boundary = out.len();
    muxer.begin_pending();
    assert!(muxer.push_pending(second, &mut out));
    (muxer, out, boundary)
}

// ---------------------------------------------------------------------------
// Slate selection and retry rules
// ---------------------------------------------------------------------------

#[test]
fn capacity_errors_select_the_tuners_busy_slate() {
    let error = SessionStartError::Provider(AcquireError::AtCapacity {
        pool_id: "provider".into(),
        capacity: 3,
        active_sessions: 3,
    });
    let failure = StartFailure::classify(&error);
    assert_eq!(failure, StartFailure::Capacity);
    assert_eq!(failure.slate(), SlateKind::TunersBusy);
}

#[test]
fn provider_and_startup_errors_select_the_retrying_slate() {
    for error in [
        SessionStartError::StartupTimeout,
        SessionStartError::Http {
            message: "connection refused".into(),
        },
        SessionStartError::Process {
            adapter: SessionInputAdapter::Ffmpeg,
        },
    ] {
        let failure = StartFailure::classify(&error);
        assert_eq!(failure, StartFailure::Provider, "{error}");
        assert_eq!(failure.slate(), SlateKind::Retrying);
    }
}

#[test]
fn configuration_errors_are_not_retried_at_the_start() {
    for error in [
        SessionStartError::UnknownProvider {
            pool_id: "missing".into(),
        },
        SessionStartError::Provider(AcquireError::LeaseIdExhausted),
        SessionStartError::ProcessInputRequiresProcessAdapter,
    ] {
        assert_eq!(
            StartFailure::classify(&error),
            StartFailure::Configuration,
            "{error}"
        );
    }
    assert_eq!(StartFailure::Configuration.slate(), SlateKind::Retrying);
}

#[test]
fn capacity_retry_keeps_the_fixed_500_ms_interval() {
    let mut retry = RetrySchedule::default();
    for _ in 0..10 {
        assert_eq!(
            retry.next_delay(StartFailure::Capacity),
            Duration::from_millis(500)
        );
    }
    // Capacity retries do not grow the provider back-off.
    assert_eq!(
        retry.next_delay(StartFailure::Provider),
        Duration::from_secs(1)
    );
}

#[test]
fn provider_retry_backs_off_to_30_seconds_and_resets() {
    let mut retry = RetrySchedule::default();
    let delays: Vec<u64> = (0..8)
        .map(|_| retry.next_delay(StartFailure::Provider).as_secs())
        .collect();
    assert_eq!(delays, [1, 2, 4, 8, 16, 30, 30, 30]);
    for _ in 0..100 {
        assert_eq!(retry.next_delay(StartFailure::Provider), PROVIDER_RETRY_MAX);
    }
    retry.reset();
    assert_eq!(
        retry.next_delay(StartFailure::Provider),
        Duration::from_secs(1)
    );
}

// ---------------------------------------------------------------------------
// Readiness and countdown
// ---------------------------------------------------------------------------

fn status(buffered: bool, lead_ms: Option<u64>) -> ViewerStartupStatus {
    ViewerStartupStatus {
        buffered,
        lead: lead_ms.map(Duration::from_millis),
        closed: false,
        failed: false,
    }
}

#[test]
fn start_lead_target_is_the_paced_delay_up_to_five_seconds() {
    assert_eq!(start_lead_target(Duration::ZERO), Duration::ZERO);
    assert_eq!(
        start_lead_target(Duration::from_secs(2)),
        Duration::from_secs(2)
    );
    assert_eq!(
        start_lead_target(Duration::from_secs(30)),
        Duration::from_secs(5)
    );
}

#[test]
fn unpaced_viewers_start_at_the_first_media() {
    assert_eq!(
        viewer_readiness(Duration::ZERO, status(true, None), Duration::ZERO),
        Readiness::Ready
    );
    assert!(matches!(
        viewer_readiness(Duration::ZERO, status(false, None), Duration::ZERO),
        Readiness::Waiting { .. }
    ));
}

#[test]
fn paced_viewers_wait_for_the_lead_target() {
    let target = Duration::from_secs(5);
    assert_eq!(
        viewer_readiness(target, status(true, Some(2_000)), Duration::from_secs(2)),
        Readiness::Waiting {
            remaining: Duration::from_secs(3)
        }
    );
    assert_eq!(
        viewer_readiness(target, status(true, Some(5_000)), Duration::from_secs(5)),
        Readiness::Ready
    );
    // A slow upstream that never reaches the target starts after the limit.
    assert_eq!(
        viewer_readiness(target, status(true, Some(1_000)), Duration::from_secs(15)),
        Readiness::Ready
    );
    // An unknown lead starts after the target time.
    assert_eq!(
        viewer_readiness(target, status(true, None), Duration::from_secs(5)),
        Readiness::Ready
    );
}

#[test]
fn viewers_without_media_fail_after_the_limit() {
    let target = Duration::from_secs(5);
    assert!(matches!(
        viewer_readiness(target, status(false, None), Duration::from_secs(29)),
        Readiness::Waiting { .. }
    ));
    assert_eq!(
        viewer_readiness(target, status(false, None), Duration::from_secs(30)),
        Readiness::Failed
    );
    let closed = ViewerStartupStatus {
        buffered: true,
        lead: Some(Duration::from_secs(10)),
        closed: true,
        failed: false,
    };
    assert_eq!(
        viewer_readiness(target, closed, Duration::ZERO),
        Readiness::Failed
    );
}

#[test]
fn viewers_with_a_session_failure_fail_even_with_buffered_packets() {
    // After a provider failure the session writes null keepalive packets.
    // They make the viewer look buffered, but they are not live media.
    let failed = ViewerStartupStatus {
        failed: true,
        ..status(true, None)
    };
    for target in [Duration::ZERO, Duration::from_secs(5)] {
        assert_eq!(
            viewer_readiness(target, failed, Duration::ZERO),
            Readiness::Failed
        );
    }
    let failed_with_lead = ViewerStartupStatus {
        failed: true,
        ..status(true, Some(10_000))
    };
    assert_eq!(
        viewer_readiness(Duration::from_secs(5), failed_with_lead, Duration::ZERO),
        Readiness::Failed
    );
}

#[test]
fn countdown_rounds_up_and_is_at_least_one_second() {
    assert_eq!(countdown_seconds(Duration::ZERO), 1);
    assert_eq!(countdown_seconds(Duration::from_millis(1)), 1);
    assert_eq!(countdown_seconds(Duration::from_millis(2_001)), 3);
    assert_eq!(countdown_seconds(Duration::from_secs(5)), 5);
}

// ---------------------------------------------------------------------------
// Slate profile and FFmpeg arguments
// ---------------------------------------------------------------------------

#[test]
fn missing_profile_data_gives_the_safe_default() {
    let profile = SlateProfile::from_measured(&MeasuredStreamProfile::default());
    assert_eq!(profile, SlateProfile::default());
    assert_eq!(profile.video, SlateVideoCodec::H264);
    assert_eq!((profile.width, profile.height), (1_280, 720));
    assert_eq!(profile.frame_rate, FrameRate::new(30, 1));
    assert_eq!(profile.audio, SlateAudioCodec::Aac);
    assert_eq!(profile.audio_channels, 2);
    assert_eq!(profile.sample_rate, 48_000);
}

#[test]
fn measured_profile_controls_the_slate_encode() {
    let profile = SlateProfile::from_measured(&MeasuredStreamProfile {
        video_codec: Some("h265".into()),
        video_width: Some(1_921),
        video_height: Some(1_081),
        video_fps: Some(29.97),
        video_bit_depth: Some(10),
        audio_codec: Some("eac3".into()),
        audio_channels: Some(6),
        audio_sample_rate: Some(44_100),
    });
    assert_eq!(profile.video, SlateVideoCodec::H265);
    assert!(profile.ten_bit);
    assert_eq!((profile.width, profile.height), (1_920, 1_080));
    assert_eq!(profile.frame_rate, FrameRate::new(30_000, 1_001));
    assert_eq!(profile.audio, SlateAudioCodec::Eac3);
    assert_eq!(profile.audio_channels, 6);
    assert_eq!(profile.sample_rate, 44_100);
}

#[test]
fn unsupported_profile_values_fall_back_one_by_one() {
    let profile = SlateProfile::from_measured(&MeasuredStreamProfile {
        video_codec: Some("mpeg2-video".into()),
        video_width: Some(10_000),
        video_height: Some(720),
        video_fps: Some(17.0),
        video_bit_depth: Some(10),
        audio_codec: Some("mp2".into()),
        audio_channels: Some(6),
        audio_sample_rate: Some(22_050),
    });
    assert_eq!(profile.video, SlateVideoCodec::Mpeg2);
    // Only an H.265 slate has a 10-bit profile.
    assert!(!profile.ten_bit);
    assert_eq!((profile.width, profile.height), (1_280, 720));
    assert_eq!(profile.frame_rate, FrameRate::new(30, 1));
    assert_eq!(profile.audio, SlateAudioCodec::Mp2);
    // MP2 has no 5.1 layout in the slate encoder.
    assert_eq!(profile.audio_channels, 2);
    assert_eq!(profile.sample_rate, 48_000);
    assert_eq!(nearest_frame_rate(25.0), Some(FrameRate::new(25, 1)));
    assert_eq!(
        nearest_frame_rate(59.94),
        Some(FrameRate::new(60_000, 1_001))
    );
    assert_eq!(nearest_frame_rate(f64::NAN), None);
}

#[test]
fn stored_rates_from_coarse_timestamps_snap_to_the_standard_rate() {
    // Earlier releases stored 58.82 for 59.94 fps streams.
    assert_eq!(
        nearest_frame_rate(58.82),
        Some(FrameRate::new(60_000, 1_001))
    );
    assert_eq!(
        nearest_frame_rate(29.5),
        Some(FrameRate::new(30_000, 1_001))
    );
    assert_eq!(nearest_frame_rate(27.0), None);
}

#[test]
fn buffered_viewers_wait_longer_before_a_slate() {
    let deadline = Instant::now();
    assert_eq!(grace_limit(deadline, status(false, None)), deadline);
    assert_eq!(
        grace_limit(deadline, status(true, Some(1_000))),
        deadline + BUFFERED_GRACE_EXTENSION
    );
    let closed = ViewerStartupStatus {
        closed: true,
        ..status(true, Some(1_000))
    };
    assert_eq!(grace_limit(deadline, closed), deadline);
    let failed = ViewerStartupStatus {
        failed: true,
        ..status(true, Some(1_000))
    };
    assert_eq!(grace_limit(deadline, failed), deadline);
}

fn argument_strings(kind: SlateKind, countdown: u32, profile: &SlateProfile) -> Vec<String> {
    ffmpeg_arguments(kind, countdown, profile)
        .into_iter()
        .map(|argument| argument.into_string().unwrap())
        .collect()
}

fn value_after(arguments: &[String], flag: &str) -> String {
    let index = arguments
        .iter()
        .position(|argument| argument == flag)
        .unwrap();
    arguments[index + 1].clone()
}

#[test]
fn starting_slate_has_an_eif_countdown() {
    let arguments = argument_strings(SlateKind::Starting, 5, &SlateProfile::default());
    let filter = value_after(&arguments, "-vf");
    assert!(filter.starts_with("drawtext=text='Stream starting in %{eif"));
    assert!(filter.contains("ceil(5-t)"));
    assert!(filter.contains("seconds'"));
}

#[test]
fn busy_and_retry_slates_show_the_required_messages() {
    let busy = value_after(
        &argument_strings(SlateKind::TunersBusy, 1, &SlateProfile::default()),
        "-vf",
    );
    assert!(busy.contains("All tuners in use,"));
    assert!(busy.contains("stay tuned for one to open up"));
    let retry = value_after(
        &argument_strings(SlateKind::Retrying, 1, &SlateProfile::default()),
        "-vf",
    );
    assert!(retry.contains("Having trouble reaching this channel,"));
    assert!(retry.contains("retrying"));
}

#[test]
fn slate_arguments_follow_the_profile_and_fixed_pids() {
    let profile = SlateProfile {
        video: SlateVideoCodec::Mpeg2,
        ten_bit: false,
        width: 720,
        height: 576,
        frame_rate: FrameRate::new(25, 1),
        audio: SlateAudioCodec::Ac3,
        audio_channels: 6,
        sample_rate: 48_000,
    };
    let arguments = argument_strings(SlateKind::Retrying, 1, &profile);
    assert_eq!(arguments.first().map(String::as_str), Some("-hide_banner"));
    assert_eq!(arguments.last().map(String::as_str), Some("pipe:1"));
    assert!(arguments.contains(&"color=c=0x08111f:s=720x576:r=25/1".to_owned()));
    assert!(arguments.contains(&"anullsrc=channel_layout=5.1:sample_rate=48000".to_owned()));
    assert_eq!(value_after(&arguments, "-c:v"), "mpeg2video");
    assert_eq!(value_after(&arguments, "-c:a"), "ac3");
    assert_eq!(value_after(&arguments, "-b:a"), "448k");
    assert_eq!(value_after(&arguments, "-g"), "25");
    assert_eq!(value_after(&arguments, "-mpegts_start_pid"), "256");
    assert_eq!(value_after(&arguments, "-mpegts_pmt_start_pid"), "4096");
    assert!(arguments.iter().all(|argument| !argument.contains("://")));
}

#[test]
fn slate_encoders_have_b_frames_and_the_live_bit_depth() {
    let hevc = SlateProfile {
        video: SlateVideoCodec::H265,
        ten_bit: true,
        ..SlateProfile::default()
    };
    let arguments = argument_strings(SlateKind::Starting, 5, &hevc);
    assert_eq!(value_after(&arguments, "-c:v"), "libx265");
    assert_eq!(value_after(&arguments, "-pix_fmt"), "yuv420p10le");
    assert!(value_after(&arguments, "-x265-params").contains("bframes=4"));

    let arguments = argument_strings(SlateKind::Starting, 5, &SlateProfile::default());
    assert_eq!(value_after(&arguments, "-c:v"), "libx264");
    assert_eq!(value_after(&arguments, "-pix_fmt"), "yuv420p");
    assert_eq!(value_after(&arguments, "-bf"), "3");
    // The zero-latency tune removes the B-frames.
    assert!(!arguments.contains(&"zerolatency".to_owned()));
}

#[test]
fn live_values_replace_the_stored_values() {
    let stored = MeasuredStreamProfile {
        video_codec: Some("hevc".into()),
        video_width: Some(1_920),
        video_height: Some(1_080),
        video_fps: Some(50.0),
        video_bit_depth: Some(10),
        audio_codec: Some("aac".into()),
        audio_channels: Some(2),
        audio_sample_rate: Some(44_100),
    };
    assert_eq!(stored.with_live(&StreamMetadata::default()), stored);

    // The same codec under another name keeps the stored values.
    let same = stored.with_live(&StreamMetadata {
        video_codec: Some("h265".into()),
        audio_codec: Some("aac".into()),
        ..StreamMetadata::default()
    });
    assert_eq!(same.video_width, Some(1_920));
    assert_eq!(same.video_bit_depth, Some(10));
    assert_eq!(same.audio_sample_rate, Some(44_100));

    // Another codec removes the values that belong to the old codec.
    let other = stored.with_live(&StreamMetadata {
        video_codec: Some("h264".into()),
        audio_codec: Some("ac3".into()),
        audio_channels: Some(6),
        ..StreamMetadata::default()
    });
    assert_eq!(
        other,
        MeasuredStreamProfile {
            video_codec: Some("h264".into()),
            audio_codec: Some("ac3".into()),
            audio_channels: Some(6),
            ..MeasuredStreamProfile::default()
        }
    );

    let live = stored.with_live(&StreamMetadata {
        video_codec: Some("h264".into()),
        video_width: Some(1_280),
        video_height: Some(720),
        video_fps: Some(25.0),
        video_bit_depth: Some(8),
        audio_codec: Some("aac".into()),
        audio_channels: Some(1),
        audio_sample_rate: Some(48_000),
    });
    assert_eq!(live.video_height, Some(720));
    assert_eq!(live.video_fps, Some(25.0));
    assert_eq!(live.video_bit_depth, Some(8));
    assert_eq!(live.audio_channels, Some(1));
    assert_eq!(live.audio_sample_rate, Some(48_000));
}

#[test]
fn slate_command_uses_the_fixed_ffmpeg_executable() {
    let command =
        FfmpegInputAdapter::new().slate_command(SlateKind::TunersBusy, 1, &SlateProfile::default());
    assert_eq!(command.executable(), std::ffi::OsStr::new("ffmpeg"));
    assert_eq!(
        command.arguments(),
        ffmpeg_arguments(SlateKind::TunersBusy, 1, &SlateProfile::default()).as_slice()
    );
}

// ---------------------------------------------------------------------------
// Splice packet rules
// ---------------------------------------------------------------------------

#[test]
fn first_segment_starts_with_pat_and_pmt_and_no_discontinuity() {
    let mut muxer = SpliceMuxer::new();
    let mut out = BytesMut::new();
    muxer.begin_pending();
    assert!(muxer.push_pending(&program(LAYOUT_A, 900_000, 30, 15, 0), &mut out));
    let packets = parse_output(&out);
    assert_eq!(packets[0].pid, PAT_PID);
    assert_eq!(packets[1].pid, SLATE_PMT_PID);
    assert!(packets.iter().all(|packet| !packet.discontinuity));
    assert_eq!(muxer.splices(), 1);
    // The first segment keeps its own timestamps.
    let first_pcr = packets.iter().find_map(|packet| packet.pcr).unwrap();
    assert_eq!(first_pcr, 900_000);
}

#[test]
fn output_uses_only_the_fixed_pids() {
    let (_, out, _) = splice(
        &program(LAYOUT_A, 900_000, 30, 15, 0),
        &program(LAYOUT_B, 50_000, 30, 15, 0),
    );
    let packets = parse_output(&out);
    for packet in &packets {
        assert!(
            matches!(
                packet.pid,
                PAT_PID | SLATE_PMT_PID | SLATE_VIDEO_PID | SLATE_AUDIO_PID
            ),
            "unexpected PID {:#x}",
            packet.pid
        );
    }
    assert!(packets.iter().any(|packet| packet.pid == SLATE_VIDEO_PID));
    assert!(packets.iter().any(|packet| packet.pid == SLATE_AUDIO_PID));
}

#[test]
fn output_pat_and_pmt_are_valid_and_describe_the_fixed_layout() {
    let (_, out, _) = splice(
        &program(LAYOUT_A, 900_000, 30, 15, 0),
        &program(LAYOUT_B, 50_000, 30, 15, 0),
    );
    let mut versions = Vec::new();
    for packet in packets_of(&out) {
        let pid = packet_pid(packet);
        if pid != PAT_PID && pid != SLATE_PMT_PID {
            continue;
        }
        let section = section_of(packet);
        assert_eq!(mpeg_crc32(section), 0, "PSI CRC on PID {pid:#x}");
        if pid == PAT_PID {
            assert_eq!(&section[8..12], &[0x00, 0x01, 0xf0, 0x00]);
            continue;
        }
        let map = ProgramMap::from_pmt(section).unwrap();
        assert_eq!(map.pcr_pid, Some(SLATE_VIDEO_PID));
        let video = map.video.unwrap();
        assert_eq!((video.pid, video.stream_type), (SLATE_VIDEO_PID, 0x1b));
        let audio = map.audio.unwrap();
        assert_eq!((audio.pid, audio.stream_type), (SLATE_AUDIO_PID, 0x0f));
        // The audio language descriptor stays.
        assert_eq!(audio.descriptors, [0x0a, 0x04, b'e', b'n', b'g', 0x00]);
        versions.push((section[5] >> 1) & 0x1f);
    }
    versions.dedup();
    assert_eq!(versions, [1, 2], "each segment has a new PMT version");
}

#[test]
fn splice_sends_pat_pmt_then_discontinuity_markers() {
    let (_, out, boundary) = splice(
        &program(LAYOUT_A, 900_000, 30, 15, 0),
        &program(LAYOUT_B, 50_000, 30, 15, 0),
    );
    let after = parse_output(&out[boundary..]);
    assert_eq!(after[0].pid, PAT_PID);
    assert_eq!(after[1].pid, SLATE_PMT_PID);
    let markers: Vec<&OutPacket> = after[2..4].iter().collect();
    let mut marker_pids: Vec<u16> = markers.iter().map(|packet| packet.pid).collect();
    marker_pids.sort_unstable();
    assert_eq!(marker_pids, [SLATE_VIDEO_PID, SLATE_AUDIO_PID]);
    for marker in markers {
        assert!(marker.discontinuity);
        assert!(!marker.has_payload);
    }
    // The first media packet after the markers is a video keyframe start.
    assert_eq!(after[4].pid, SLATE_VIDEO_PID);
    assert!(after[4].start);
    assert!(after[4].pcr.is_some());
}

#[test]
fn splice_keeps_pcr_pts_and_dts_monotonic_when_the_input_goes_back() {
    let (_, out, boundary) = splice(
        &program(LAYOUT_A, 900_000, 30, 15, 0),
        &program(LAYOUT_B, 50_000, 30, 15, 0),
    );
    let packets = parse_output(&out);
    let pcrs: Vec<u64> = packets.iter().filter_map(|packet| packet.pcr).collect();
    assert_increasing("PCR", &pcrs);
    for pid in [SLATE_VIDEO_PID, SLATE_AUDIO_PID] {
        let pts: Vec<u64> = packets
            .iter()
            .filter(|packet| packet.pid == pid)
            .filter_map(|packet| packet.pts)
            .collect();
        assert_increasing("PTS", &pts);
    }
    let dts: Vec<u64> = packets.iter().filter_map(|packet| packet.dts).collect();
    assert_increasing("DTS", &dts);

    // The last PES of each stream lasts one frame. The first spliced
    // timestamp comes one frame after that end.
    let before = parse_output(&out[..boundary]);
    let last_pts = before.iter().filter_map(|packet| packet.pts).max().unwrap();
    let first_new_pcr = parse_output(&out[boundary..])
        .iter()
        .find_map(|packet| packet.pcr)
        .unwrap();
    assert_eq!(first_new_pcr, last_pts + FRAME_TICKS + SPLICE_STEP_TICKS);
}

#[test]
fn splice_stays_monotonic_across_the_33_bit_wrap() {
    let near_wrap = TIMESTAMP_MASK - 20 * FRAME_TICKS;
    let (_, out, _) = splice(
        &program(LAYOUT_A, near_wrap, 30, 15, 0),
        &program(LAYOUT_B, 123_456, 30, 15, 0),
    );
    let packets = parse_output(&out);
    let pcrs: Vec<u64> = packets.iter().filter_map(|packet| packet.pcr).collect();
    assert!(pcrs.iter().any(|pcr| *pcr < near_wrap), "the PCR wraps");
    assert_increasing("PCR", &pcrs);
    let pts: Vec<u64> = packets
        .iter()
        .filter(|packet| packet.pid == SLATE_VIDEO_PID)
        .filter_map(|packet| packet.pts)
        .collect();
    assert_increasing("PTS", &pts);
}

#[test]
fn continuity_counters_continue_across_the_splice() {
    let (_, out, _) = splice(
        &program(LAYOUT_A, 900_000, 37, 15, 0),
        &program(LAYOUT_B, 50_000, 30, 15, 0),
    );
    assert_continuity(&parse_output(&out));
}

#[test]
fn pending_segment_waits_for_a_keyframe() {
    let mut muxer = SpliceMuxer::new();
    let mut out = BytesMut::new();
    muxer.begin_pending();
    assert!(muxer.push_pending(&program(LAYOUT_A, 900_000, 30, 15, 0), &mut out));
    muxer.begin_pending();
    let second = program(LAYOUT_B, 50_000, 30, 30, 10);
    let split = second
        .chunks_exact(MPEG_TS_PACKET_SIZE)
        .position(|packet| {
            packet_pid(packet) == 0x411 && payload_unit_start(packet) && is_keyframe(packet, 0x1b)
        })
        .unwrap()
        * MPEG_TS_PACKET_SIZE;
    let before = out.len();
    assert!(!muxer.push_pending(&second[..split], &mut out));
    assert_eq!(out.len(), before, "no packets before the keyframe");
    assert!(muxer.has_pending());
    assert!(muxer.push_pending(&second[split..], &mut out));
    assert!(!muxer.has_pending());
    let after = parse_output(&out[before..]);
    let first_media = after
        .iter()
        .find(|packet| packet.pid == SLATE_VIDEO_PID && packet.has_payload)
        .unwrap();
    assert!(first_media.start);
}

#[test]
fn current_segment_continues_until_the_pending_segment_starts() {
    let mut muxer = SpliceMuxer::new();
    let mut out = BytesMut::new();
    muxer.begin_pending();
    let slate = program(LAYOUT_A, 900_000, 60, 15, 0);
    let (first, rest) = slate.split_at(slate.len() / 2);
    assert!(muxer.push_pending(first, &mut out));
    muxer.begin_pending();
    // The live input has no keyframe yet, so the slate continues.
    let live = program(LAYOUT_B, 50_000, 30, 30, 10);
    let split = 10 * 4 * MPEG_TS_PACKET_SIZE;
    assert!(!muxer.push_pending(&live[..split], &mut out));
    let before = out.len();
    muxer.push_current(rest, &mut out);
    assert!(out.len() > before);
    assert!(muxer.push_pending(&live[split..], &mut out));
    let packets = parse_output(&out);
    assert_increasing(
        "PCR",
        &packets
            .iter()
            .filter_map(|packet| packet.pcr)
            .collect::<Vec<_>>(),
    );
    assert_continuity(&packets);
}

#[test]
fn spliced_audio_starts_with_the_first_video_frame() {
    let slate = program(LAYOUT_A, 900_000, 30, 15, 0);
    // The live audio runs one second ahead of the live video in the mux.
    let live = program_with_audio_lead(LAYOUT_B, 50_000, 120, 60, 10, 90_000);
    let (_, out, boundary) = splice(&slate, &live);
    let after = parse_output(&out[boundary..]);
    let first_video = after
        .iter()
        .find_map(|packet| {
            (packet.pid == SLATE_VIDEO_PID)
                .then_some(packet.pts)
                .flatten()
        })
        .unwrap();
    let audio: Vec<u64> = after
        .iter()
        .filter(|packet| packet.pid == SLATE_AUDIO_PID)
        .filter_map(|packet| packet.pts)
        .collect();
    assert!(!audio.is_empty(), "live audio starts");
    let first_audio = audio[0];
    let ahead = first_audio.wrapping_sub(first_video) & TIMESTAMP_MASK;
    assert!(
        ahead < TIMESTAMP_HALF_RANGE,
        "audio PTS {first_audio} is before the first video PTS {first_video}"
    );
    assert!(
        ahead <= FRAME_TICKS,
        "audio starts with the first video frame"
    );
    assert_continuity(&parse_output(&out));
}

#[test]
fn audio_on_another_timeline_is_not_held_back() {
    let slate = program(LAYOUT_A, 900_000, 30, 15, 0);
    // An audio PTS 30 seconds behind the video is not a mux lead.
    let live = program_with_audio_lead(LAYOUT_B, 50_000, 60, 30, 10, 30 * 90_000);
    let (_, out, boundary) = splice(&slate, &live);
    let after = parse_output(&out[boundary..]);
    let video_start = after
        .iter()
        .position(|packet| packet.pid == SLATE_VIDEO_PID && packet.has_payload)
        .unwrap();
    let audio_start = after
        .iter()
        .position(|packet| packet.pid == SLATE_AUDIO_PID && packet.has_payload)
        .unwrap();
    assert!(
        audio_start < video_start + 8,
        "audio starts at the next PES"
    );
}

#[test]
fn audio_only_programs_start_at_an_audio_pes() {
    let layout = InputLayout {
        video_pid: None,
        audio_pid: 0x301,
        pcr_pid: 0x301,
    };
    let mut muxer = SpliceMuxer::new();
    let mut out = BytesMut::new();
    muxer.begin_pending();
    assert!(muxer.push_pending(&program(layout, 900_000, 10, 5, 0), &mut out));
    let packets = parse_output(&out);
    let map = ProgramMap::from_pmt(section_of(&out[MPEG_TS_PACKET_SIZE..])).unwrap();
    assert!(map.video.is_none());
    assert_eq!(map.pcr_pid, Some(SLATE_AUDIO_PID));
    assert!(packets.iter().any(|packet| packet.pid == SLATE_AUDIO_PID));
}

#[test]
fn input_pat_repeats_become_output_pat_and_pmt() {
    let mut muxer = SpliceMuxer::new();
    let mut out = BytesMut::new();
    muxer.begin_pending();
    assert!(muxer.push_pending(&program(LAYOUT_A, 900_000, 45, 15, 0), &mut out));
    let packets = parse_output(&out);
    let pat_packets = packets
        .iter()
        .filter(|packet| packet.pid == PAT_PID)
        .count();
    let program_map_packets = packets
        .iter()
        .filter(|packet| packet.pid == SLATE_PMT_PID)
        .count();
    assert_eq!(pat_packets, 3);
    assert_eq!(program_map_packets, 3);
}

#[test]
fn fixture_splices_to_itself_with_valid_packet_rules() {
    let fixture: &[u8] = include_bytes!("../../../../tests/fixtures/ts/h264_720p_aac.ts");
    let (_, out, boundary) = splice(fixture, fixture);
    let packets = parse_output(&out);
    assert_continuity(&packets);
    let pcrs: Vec<u64> = packets.iter().filter_map(|packet| packet.pcr).collect();
    assert!(pcrs.len() > 4);
    assert_increasing("PCR", &pcrs);
    for pid in [SLATE_VIDEO_PID, SLATE_AUDIO_PID] {
        let dts_or_pts: Vec<u64> = packets
            .iter()
            .filter(|packet| packet.pid == pid)
            .filter_map(|packet| packet.dts.or(packet.pts))
            .collect();
        assert!(dts_or_pts.len() > 2, "PID {pid:#x} has media");
        assert_increasing("decode time", &dts_or_pts);
    }
    let after = parse_output(&out[boundary..]);
    assert_eq!(after[0].pid, PAT_PID);
    assert_eq!(after[1].pid, SLATE_PMT_PID);
    assert!(after[2].discontinuity);
}

// ---------------------------------------------------------------------------
// Fixed video codec
// ---------------------------------------------------------------------------

const HEVC_FIXTURE: &[u8] =
    include_bytes!("../../../../tests/fixtures/ts/hevc_main10_1080p_aac.ts");
const H264_FIXTURE: &[u8] = include_bytes!("../../../../tests/fixtures/ts/h264_720p_aac.ts");

/// A muxer with a fixed video codec that has H.264 output.
fn fixed_h264_muxer() -> SpliceMuxer {
    let mut muxer = SpliceMuxer::with_fixed_video_codec();
    muxer.begin_pending();
    assert!(muxer.push_pending(&program(LAYOUT_A, 0, 5, 5, 0), &mut BytesMut::new()));
    muxer
}

#[test]
fn fixed_codec_output_never_gets_a_second_video_codec() {
    let mut muxer = fixed_h264_muxer();
    muxer.begin_pending();
    let mut out = BytesMut::new();
    assert!(!muxer.push_pending(HEVC_FIXTURE, &mut out));
    assert!(muxer.video_codec_changed());
    assert!(out.is_empty());

    // An output that can change its codec continues.
    let (muxer, _, _) = splice(&program(LAYOUT_A, 0, 5, 5, 0), HEVC_FIXTURE);
    assert!(!muxer.video_codec_changed());
}

#[test]
fn fixed_codec_output_continues_with_the_same_codec() {
    let mut muxer = fixed_h264_muxer();
    muxer.begin_pending();
    let mut out = BytesMut::new();
    assert!(muxer.push_pending(H264_FIXTURE, &mut out));
    assert!(!muxer.video_codec_changed());
    assert!(!out.is_empty());
    assert!(same_video_codec(0x01, 0x02));
    assert!(!same_video_codec(H264, H265));
}

#[test]
fn fixed_codec_output_stops_when_the_live_program_changes_codec() {
    let mut muxer = fixed_h264_muxer();
    let mut out = BytesMut::new();
    let mut psi = input_pat().to_vec();
    psi.extend_from_slice(&input_pmt_with_video(LAYOUT_A, H265));
    muxer.push_current(&psi, &mut out);
    assert!(muxer.video_codec_changed());
    out.clear();
    muxer.push_current(&program(LAYOUT_A, 90_000, 5, 5, 0), &mut out);
    assert!(out.is_empty());
}

// ---------------------------------------------------------------------------
// Live format before the first slate
// ---------------------------------------------------------------------------

/// The behavior of the test provider.
#[derive(Clone, Copy)]
struct Upstream {
    /// `None` gives an HTTP error for each request.
    media: Option<&'static [u8]>,
    delay: Duration,
}

/// Starts a provider that sends its media one time and then stays open.
async fn start_upstream(upstream: Upstream) -> HttpTsSourceSpec {
    use axum::{Router, body::Body, http::StatusCode, response::IntoResponse, routing::get};

    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/live.ts",
        get(move || async move {
            let Some(media) = upstream.media else {
                return StatusCode::BAD_GATEWAY.into_response();
            };
            let body = async_stream::stream! {
                tokio::time::sleep(upstream.delay).await;
                yield Ok::<_, std::convert::Infallible>(Bytes::from_static(media));
                pending::<()>().await;
            };
            Body::from_stream(body).into_response()
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut source = HttpTsSourceSpec::new(
        crate::HttpTsSessionKey::new("provider", "channel", 1),
        format!("http://{address}/live.ts"),
        MpegTsRingConfig::new(4_096, 4_096).unwrap(),
    );
    source.set_stream_id("stream-1");
    source.set_adapter_policy(crate::InputAdapterPolicy::NativeTs);
    // The fixtures have less media than this lead, so the viewer waits.
    source.set_viewer_delay(Duration::from_secs(20));
    source
}

fn test_manager() -> HttpTsSessionManager {
    let manager = HttpTsSessionManager::new(reqwest::Client::new());
    manager.configure_provider(crate::ProviderSpec::new("provider", 1));
    manager
}

type Formats = Arc<std::sync::Mutex<Vec<StreamMetadata>>>;

/// Options with short waits. The second value gets the reported formats.
fn test_options(measured: MeasuredStreamProfile, codec_wait: u64) -> (SlateOptions, Formats) {
    let formats = Formats::default();
    let reported = Arc::clone(&formats);
    let options = SlateOptions::new(measured)
        .with_grace(Duration::from_millis(100))
        .with_codec_wait(Duration::from_millis(codec_wait))
        .with_format_hook(Arc::new(move |metadata, stream| {
            assert_eq!(stream, Some("stream-1"));
            reported.lock().unwrap().push(metadata.clone());
        }));
    (options, formats)
}

fn stored_h264() -> MeasuredStreamProfile {
    MeasuredStreamProfile {
        video_codec: Some("h264".into()),
        ..MeasuredStreamProfile::default()
    }
}

#[tokio::test]
async fn slow_upstream_gives_the_slate_its_codec() {
    let source = start_upstream(Upstream {
        media: Some(HEVC_FIXTURE),
        delay: Duration::from_millis(600),
    })
    .await;
    let (options, formats) = test_options(MeasuredStreamProfile::default(), 20_000);
    let mut driver = SlateDriver::new(test_manager(), source, options.with_fixed_video_codec());
    // The known codec must end the 20 s codec wait. The buffered viewer then
    // waits only its normal extra time.
    let deadline = Instant::now() + Duration::from_millis(100);
    let result = tokio::time::timeout(Duration::from_secs(15), driver.wait_for_live(deadline))
        .await
        .expect("the measured codec must end the wait");
    assert!(result.is_none());
    assert_eq!(driver.profile.video, SlateVideoCodec::H265);
    assert!(driver.profile.ten_bit);
    assert_eq!(
        (driver.profile.width, driver.profile.height),
        (1_920, 1_080)
    );
    // The live rate is 60000/1001. The H.265 slate has half of it.
    assert_eq!(driver.profile.frame_rate, FrameRate::new(60_000, 2_002));
    let formats = formats.lock().unwrap();
    assert_eq!(formats.len(), 1);
    assert_eq!(formats[0].video_codec.as_deref(), Some("h265"));
}

#[tokio::test]
async fn silent_upstream_gets_a_slate_after_the_codec_wait() {
    let source = start_upstream(Upstream {
        media: Some(HEVC_FIXTURE),
        delay: Duration::from_mins(1),
    })
    .await;
    let (options, formats) = test_options(MeasuredStreamProfile::default(), 700);
    let started = Instant::now();
    let opened = open_with_slates(test_manager(), source, options).await;
    assert!(matches!(opened, SlatedOpen::Slated(_)), "{opened:?}");
    let waited = started.elapsed();
    assert!(waited >= Duration::from_millis(800), "{waited:?}");
    assert!(waited < Duration::from_secs(5), "{waited:?}");
    assert!(formats.lock().unwrap().is_empty());
}

#[tokio::test]
async fn stored_codec_needs_no_codec_wait() {
    let source = start_upstream(Upstream {
        media: Some(H264_FIXTURE),
        delay: Duration::from_mins(1),
    })
    .await;
    let (options, _) = test_options(stored_h264(), 60_000);
    assert!(format!("{options:?}").contains("fixed_video_codec: false"));
    let opened = tokio::time::timeout(
        Duration::from_secs(5),
        open_with_slates(test_manager(), source, options),
    )
    .await
    .expect("a stored codec must not wait for the live codec");
    assert!(matches!(opened, SlatedOpen::Slated(_)), "{opened:?}");
}

#[tokio::test]
async fn failed_upstream_waits_only_for_a_fixed_codec_output() {
    let source = start_upstream(Upstream {
        media: None,
        delay: Duration::ZERO,
    })
    .await;
    let manager = test_manager();
    let now = Instant::now();
    let deadline = now + Duration::from_secs(5);
    let limit = |measured, fixed| {
        let (mut options, _) = test_options(measured, 1_500);
        if fixed {
            options = options.with_fixed_video_codec();
        }
        let mut driver = SlateDriver::new(manager.clone(), source.clone(), options);
        driver.fail(StartFailure::Provider);
        driver.slate_limit(deadline, now)
    };
    assert_eq!(limit(MeasuredStreamProfile::default(), false), now);
    assert_eq!(limit(stored_h264(), true), now);
    assert_eq!(
        limit(MeasuredStreamProfile::default(), true),
        deadline + Duration::from_millis(1_500)
    );

    // The request retries the provider during the wait, then gets a slate.
    let (options, _) = test_options(MeasuredStreamProfile::default(), 1_500);
    let started = Instant::now();
    let opened = open_with_slates(manager, source, options.with_fixed_video_codec()).await;
    assert!(matches!(opened, SlatedOpen::Slated(_)), "{opened:?}");
    assert!(started.elapsed() >= Duration::from_millis(1_600));
}

#[tokio::test]
async fn unknown_provider_fails_without_a_slate() {
    let source = start_upstream(Upstream {
        media: None,
        delay: Duration::ZERO,
    })
    .await;
    let (options, _) = test_options(MeasuredStreamProfile::default(), 1_000);
    let manager = HttpTsSessionManager::new(reqwest::Client::new());
    let opened = open_with_slates(manager, source, options).await;
    assert!(matches!(opened, SlatedOpen::Failed(_)), "{opened:?}");
}

/// Opens the upstream after an H.264 slate and splices until the first live
/// output or the end of the stream.
async fn splice_after_h264_slate(media: &'static [u8]) -> (SlateDriver, BytesMut, Formats) {
    let source = start_upstream(Upstream {
        media: Some(media),
        delay: Duration::ZERO,
    })
    .await;
    let manager = test_manager();
    let (options, formats) = test_options(stored_h264(), 0);
    let viewer = manager.try_open(source.clone()).await.unwrap();
    let mut driver = SlateDriver::new(manager, source, options.with_fixed_video_codec());
    driver.muxer = fixed_h264_muxer();
    let mut out = BytesMut::new();
    driver.on_live_event(LiveEvent::Opened(Ok(viewer)), &mut out);
    let viewer = driver
        .take_waiting_viewer()
        .expect("the viewer waits for its lead");
    assert!(driver.take_waiting_viewer().is_none());
    driver.begin_splice(viewer);
    tokio::time::timeout(Duration::from_secs(10), async {
        while !driver.finished && !matches!(driver.live, LiveState::Live(_)) {
            let event = next_live_event(&mut driver.live).await;
            driver.on_live_event(event, &mut out);
        }
    })
    .await
    .expect("live media must arrive");
    (driver, out, formats)
}

#[tokio::test]
async fn other_live_codec_ends_the_fixed_codec_output() {
    let (driver, out, formats) = splice_after_h264_slate(HEVC_FIXTURE).await;
    assert!(driver.finished);
    assert!(out.is_empty(), "no H.265 media follows the H.264 slate");
    // The slate profile of the open output did not change, but the relay
    // reported the live format for the next open.
    assert_eq!(driver.profile.video, SlateVideoCodec::H264);
    let formats = formats.lock().unwrap();
    assert_eq!(formats[0].video_codec.as_deref(), Some("h265"));
}

#[tokio::test]
async fn same_live_codec_continues_the_fixed_codec_output() {
    let (driver, out, _) = splice_after_h264_slate(H264_FIXTURE).await;
    assert!(!driver.finished);
    assert!(!out.is_empty());
}

#[tokio::test]
async fn full_provider_pool_gets_its_slate_at_once() {
    let source = start_upstream(Upstream {
        media: Some(H264_FIXTURE),
        delay: Duration::ZERO,
    })
    .await;
    let manager = test_manager();
    let mut other = HttpTsSourceSpec::new(
        crate::HttpTsSessionKey::new("provider", "other", 1),
        "http://127.0.0.1:1/live.ts",
        MpegTsRingConfig::new(4_096, 4_096).unwrap(),
    );
    other.set_adapter_policy(crate::InputAdapterPolicy::NativeTs);
    // The only connection of the pool serves another channel.
    let _viewer = manager.try_open(source).await.unwrap();
    let (options, _) = test_options(stored_h264(), 0);
    let started = Instant::now();
    let opened = open_with_slates(manager, other, options.with_grace(Duration::from_secs(5))).await;
    assert!(matches!(opened, SlatedOpen::Slated(_)), "{opened:?}");
    assert!(started.elapsed() < Duration::from_secs(1));
}

/// A driver and a viewer whose ring has the format of the media.
async fn waiting_driver(
    media: &'static [u8],
    measured: MeasuredStreamProfile,
) -> (SlateDriver, ViewerHandle) {
    let source = start_upstream(Upstream {
        media: Some(media),
        delay: Duration::ZERO,
    })
    .await;
    let manager = test_manager();
    let (options, _) = test_options(measured, 0);
    let viewer = manager.try_open(source.clone()).await.unwrap();
    let mut data = viewer.passive_cursor();
    let driver = SlateDriver::new(manager, source, options.with_fixed_video_codec());
    // Wait until the ring has the media format.
    let mut analyzer = PassiveStreamAnalyzer::new();
    while !analyzer.knows_slate_format() {
        match data.next(SLATE_BATCH_PACKETS).await.unwrap() {
            RingRead::Packets { bytes, .. } => analyzer.push(&bytes),
            other => panic!("the ring must have media: {other:?}"),
        }
    }
    (driver, viewer)
}

#[tokio::test]
async fn live_media_that_wins_the_race_gives_later_slates_its_codec() {
    let (mut driver, viewer) = waiting_driver(HEVC_FIXTURE, stored_h264()).await;
    let mut out = BytesMut::new();
    // The H.264 slate was requested, but it has no output yet.
    driver.shown = Some(SlateKind::Starting);
    driver.accept_viewer(viewer);
    driver.muxer.begin_pending();
    assert!(driver.muxer.push_pending(HEVC_FIXTURE, &mut out));
    assert_eq!(driver.profile.video, SlateVideoCodec::H264);
    assert_eq!(
        driver.slate_profile().unwrap().video,
        SlateVideoCodec::H265,
        "the output codec wins before the format is known"
    );
    driver.read_format();
    let profile = driver.slate_profile().unwrap();
    assert_eq!(profile.video, SlateVideoCodec::H265);
    assert!(profile.ten_bit);
}

/// Gives the fixture to a driver as the data of one slate process.
#[allow(clippy::unnecessary_wraps)] // The driver reads a result.
fn slate_read(media: &'static [u8]) -> Result<RingRead, RingReadError> {
    Ok(RingRead::Packets {
        generation: 0,
        first_sequence: 0,
        bytes: Bytes::from_static(media),
    })
}

#[tokio::test]
async fn slate_in_another_codec_ends_the_fixed_codec_output() {
    for current in [false, true] {
        let (mut driver, _viewer) = waiting_driver(H264_FIXTURE, stored_h264()).await;
        driver.muxer = fixed_h264_muxer();
        let mut out = BytesMut::new();
        if current {
            driver.on_active_read(slate_read(HEVC_FIXTURE), &mut out);
        } else {
            driver.muxer.begin_pending();
            driver.on_incoming_read(slate_read(HEVC_FIXTURE), &mut out);
        }
        assert!(driver.finished, "current: {current}");
    }
}

#[tokio::test]
async fn codec_without_a_slate_waits_for_live_media() {
    let mpeg4 = MeasuredStreamProfile {
        video_codec: Some("mpeg4-video".into()),
        ..MeasuredStreamProfile::default()
    };
    let (mut driver, viewer) = waiting_driver(H264_FIXTURE, mpeg4.clone()).await;
    assert_eq!(driver.desired_slate(), None);
    driver.ensure_slate();
    assert!(driver.incoming.is_none() && driver.shown.is_none());
    // The live media has a codec that a slate can have.
    driver.accept_viewer(viewer);
    driver.read_format();
    assert_eq!(driver.desired_slate(), Some(SlateKind::Starting));
    // An open MPEG-4 output gets no slate after a failure.
    driver.muxer = SpliceMuxer::with_fixed_video_codec();
    driver.muxer.first_video_type = Some(0x10);
    assert_eq!(driver.desired_slate(), None);

    // An output that can change its codec keeps the default slate.
    let (options, _) = test_options(mpeg4, 0);
    let driver = SlateDriver::new(driver.media.clone(), driver.source.clone(), options);
    assert_eq!(driver.desired_slate(), Some(SlateKind::Starting));
}

#[test]
fn audio_only_program_does_not_reset_the_fixed_codec() {
    let mut muxer = fixed_h264_muxer();
    let mut out = BytesMut::new();
    let audio_only = InputLayout {
        video_pid: None,
        audio_pid: LAYOUT_A.audio_pid,
        pcr_pid: LAYOUT_A.audio_pid,
    };
    let psi = |pmt: [u8; MPEG_TS_PACKET_SIZE]| [input_pat(), pmt].concat();
    muxer.push_current(&psi(input_pmt(audio_only)), &mut out);
    assert!(!muxer.video_codec_changed());
    muxer.push_current(&psi(input_pmt_with_video(LAYOUT_A, H265)), &mut out);
    assert!(muxer.video_codec_changed());
}

#[tokio::test]
async fn format_probe_stops_at_its_byte_limit() {
    let (_driver, viewer) = waiting_driver(HEVC_FIXTURE, stored_h264()).await;
    let mut probe = FormatProbe::new(&viewer);
    // The video of this open ring has no readable header.
    let ring = crate::MpegTsRing::new(MpegTsRingConfig::new(64, 64).unwrap());
    let video = ts_packet(0x300, true, 0, None, false, &[0xab; 100]);
    ring.push(&[input_pat(), input_pmt(LAYOUT_A), video].concat())
        .unwrap();
    probe.cursor = Some(ring.subscribe());
    probe.remaining_bytes = 4 * MPEG_TS_PACKET_SIZE;
    probe.poll();
    assert!(probe.cursor.is_some(), "the probe reads to its limit");
    ring.push(&video.repeat(4)).unwrap();
    probe.poll();
    assert!(probe.cursor.is_none());
    assert_eq!(probe.remaining_bytes, 0);
    // The media belongs to one stream only while the session stays on it.
    assert_eq!(probe.stream_id().as_deref(), Some("stream-1"));
    probe.first_stream = Some("stream-2".into());
    assert_eq!(probe.stream_id(), None);
}

#[test]
fn h265_slates_have_a_limited_pixel_rate() {
    let rate = |codec: &str, width, height, fps| {
        SlateProfile::from_measured(&MeasuredStreamProfile {
            video_codec: Some(codec.into()),
            video_width: Some(width),
            video_height: Some(height),
            video_fps: Some(fps),
            video_bit_depth: Some(10),
            ..MeasuredStreamProfile::default()
        })
    };
    for (width, height, fps, expected) in [
        (3_840, 2_160, 60.0, FrameRate::new(60, 8)),
        (3_840, 2_160, 25.0, FrameRate::new(25, 4)),
        (1_920, 1_080, 59.94, FrameRate::new(60_000, 2_002)),
        (1_920, 1_080, 30.0, FrameRate::new(30, 1)),
        (1_280, 720, 60.0, FrameRate::new(60, 1)),
    ] {
        let profile = rate("h265", width, height, fps);
        assert_eq!(profile.frame_rate, expected, "{width}x{height} {fps}");
        assert_eq!(i64::from(profile.width), width);
        assert_eq!(i64::from(profile.height), height);
        assert!(profile.ten_bit);
    }
    // The H.264 encoder is fast, so its slate keeps the live rate.
    let h264 = rate("h264", 3_840, 2_160, 60.0);
    assert_eq!(h264.frame_rate, FrameRate::new(60, 1));
}

#[test]
fn analyzer_reads_dvb_audio_descriptors() {
    let mut analyzer = PassiveStreamAnalyzer::new();
    for (descriptor, codec) in [
        ([0x6a, 0x01, 0x00], "ac3"),
        ([0x7a, 0x01, 0x00], "eac3"),
        ([0x7b, 0x01, 0x00], "dts"),
        ([0x7c, 0x01, 0x00], "aac"),
    ] {
        let pmt = input_pmt_with(LAYOUT_A, H264, 0x06, &descriptor);
        analyzer.push(&[input_pat(), pmt].concat());
        assert_eq!(analyzer.metadata().audio_codec.as_deref(), Some(codec));
    }
    // Private data without an audio descriptor is not audio.
    let mut analyzer = PassiveStreamAnalyzer::new();
    let pmt = input_pmt_with(LAYOUT_A, H264, 0x06, &[0x59, 0x00]);
    analyzer.push(&[input_pat(), pmt].concat());
    assert_eq!(analyzer.metadata().audio_codec, None);
}
