//! H.265 sequence parameter set parser.

use super::{BitReader, SpsInfo};

/// The largest number of short-term reference picture sets in one SPS.
const MAX_REFERENCE_SETS: u32 = 64;
/// The largest number of pictures in one reference picture set.
const MAX_REFERENCE_PICTURES: u32 = 16;

/// Parses an unescaped H.265 SPS payload that follows the NAL header bytes.
///
/// The frame rate is `None` when the SPS has no timing data or when the data
/// after the picture size is not valid.
pub(super) fn parse_hevc_sps(rbsp: &[u8]) -> Option<SpsInfo> {
    let mut reader = BitReader::new(rbsp);
    reader.bits(4)?; // video parameter set id
    let max_sub_layers = reader.bits(3)?;
    reader.bit()?; // temporal id nesting
    skip_profile_tier_level(&mut reader, max_sub_layers)?;
    reader.ue()?; // sps id
    let chroma_format = reader.ue()?;
    if chroma_format == 3 {
        reader.bit()?;
    }
    let coded_width = reader.ue()?;
    let coded_height = reader.ue()?;
    let (mut crop_x, mut crop_y) = (0_u32, 0_u32);
    if reader.bit()? == 1 {
        crop_x = reader.ue()?.checked_add(reader.ue()?)?;
        crop_y = reader.ue()?.checked_add(reader.ue()?)?;
    }
    let (unit_x, unit_y) = match chroma_format {
        1 => (2, 2),
        2 => (2, 1),
        _ => (1, 1),
    };
    let width = coded_width.checked_sub(crop_x.checked_mul(unit_x)?)?;
    let height = coded_height.checked_sub(crop_y.checked_mul(unit_y)?)?;
    if width == 0 || height == 0 || width > 16_384 || height > 16_384 {
        return None;
    }
    let bit_depth = u8::try_from(reader.ue()?.checked_add(8)?)
        .ok()
        .filter(|depth| *depth <= 16)?;
    reader.ue()?; // chroma bit depth
    Some(SpsInfo {
        width,
        height,
        fps: parse_frame_rate(&mut reader, max_sub_layers),
        bit_depth: Some(bit_depth),
    })
}

fn skip_profile_tier_level(reader: &mut BitReader<'_>, max_sub_layers: u32) -> Option<()> {
    const PROFILE_BITS: usize = 88;
    const LEVEL_BITS: usize = 8;
    reader.skip(PROFILE_BITS + LEVEL_BITS);
    if max_sub_layers == 0 {
        return Some(());
    }
    let mut skipped = 0;
    for layer in 0..8 {
        let flags = reader.bits(2)?;
        if layer < max_sub_layers {
            skipped += if flags & 2 == 0 { 0 } else { PROFILE_BITS };
            skipped += if flags & 1 == 0 { 0 } else { LEVEL_BITS };
        }
    }
    reader.skip(skipped);
    Some(())
}

/// Reads the fields between the bit depth and the VUI timing data.
fn parse_frame_rate(reader: &mut BitReader<'_>, max_sub_layers: u32) -> Option<f64> {
    let poc_bits = reader.ue()?.checked_add(4).filter(|bits| *bits <= 16)?;
    let layers = if reader.bit()? == 1 {
        max_sub_layers + 1
    } else {
        1
    };
    for _ in 0..layers * 3 {
        reader.ue()?;
    }
    for _ in 0..6 {
        reader.ue()?; // block sizes and transform depths
    }
    if reader.bit()? == 1 && reader.bit()? == 1 {
        skip_scaling_lists(reader)?;
    }
    reader.bits(2)?; // asymmetric partitions and sample adaptive offset
    if reader.bit()? == 1 {
        reader.bits(8)?; // PCM bit depths
        reader.ue()?;
        reader.ue()?;
        reader.bit()?;
    }
    skip_reference_sets(reader)?;
    if reader.bit()? == 1 {
        let count = reader.ue()?.min(33);
        for _ in 0..count {
            reader.bits(poc_bits + 1)?;
        }
    }
    reader.bits(2)?; // temporal motion vectors and intra smoothing
    if reader.bit()? == 0 {
        return None;
    }
    parse_vui_frame_rate(reader)
}

fn skip_scaling_lists(reader: &mut BitReader<'_>) -> Option<()> {
    for size in 0..4_u32 {
        let matrices = if size == 3 { 2 } else { 6 };
        for _ in 0..matrices {
            if reader.bit()? == 0 {
                reader.ue()?;
                continue;
            }
            if size > 1 {
                reader.se()?;
            }
            for _ in 0..(1_u32 << (4 + 2 * size)).min(64) {
                reader.se()?;
            }
        }
    }
    Some(())
}

/// The picture order offsets of one reference picture set.
#[derive(Default)]
struct ReferenceSet {
    negative: Vec<i32>,
    positive: Vec<i32>,
}

fn skip_reference_sets(reader: &mut BitReader<'_>) -> Option<()> {
    let count = reader.ue()?;
    if count > MAX_REFERENCE_SETS {
        return None;
    }
    let mut previous = ReferenceSet::default();
    for index in 0..count {
        previous = if index > 0 && reader.bit()? == 1 {
            predicted_reference_set(reader, &previous)?
        } else {
            explicit_reference_set(reader)?
        };
    }
    Some(())
}

fn explicit_reference_set(reader: &mut BitReader<'_>) -> Option<ReferenceSet> {
    let negative = reader.ue()?;
    let positive = reader.ue()?;
    if negative > MAX_REFERENCE_PICTURES || positive > MAX_REFERENCE_PICTURES {
        return None;
    }
    let mut offsets = |count: u32, sign: i32| {
        let mut offset = 0_i32;
        (0..count)
            .map(|_| {
                let step = i32::try_from(reader.ue()?).ok()?.checked_add(1)?;
                offset = offset.checked_add(step.checked_mul(sign)?)?;
                reader.bit()?;
                Some(offset)
            })
            .collect::<Option<Vec<_>>>()
    };
    Some(ReferenceSet {
        negative: offsets(negative, -1)?,
        positive: offsets(positive, 1)?,
    })
}

/// Reads a set that the encoder predicts from the previous set. The number of
/// flags in the next set depends on the number of pictures in this set.
fn predicted_reference_set(
    reader: &mut BitReader<'_>,
    previous: &ReferenceSet,
) -> Option<ReferenceSet> {
    let negative_delta = reader.bit()? == 1;
    let magnitude = i32::try_from(reader.ue()?).ok()?.checked_add(1)?;
    let delta = if negative_delta {
        -magnitude
    } else {
        magnitude
    };
    let mut result = ReferenceSet::default();
    let sources = previous.negative.iter().chain(&previous.positive);
    for offset in sources.copied().chain([0]) {
        let used = reader.bit()? == 1;
        let kept = used || reader.bit()? == 1;
        let offset = offset.checked_add(delta)?;
        if kept && offset < 0 {
            result.negative.push(offset);
        } else if kept && offset > 0 {
            result.positive.push(offset);
        }
    }
    // Each list starts with the picture that is nearest to the current one.
    result
        .negative
        .sort_unstable_by_key(|offset| offset.unsigned_abs());
    result.positive.sort_unstable();
    Some(result)
}

fn parse_vui_frame_rate(reader: &mut BitReader<'_>) -> Option<f64> {
    if reader.bit()? == 1 && reader.bits(8)? == 255 {
        reader.bits(32)?; // sample aspect ratio
    }
    if reader.bit()? == 1 {
        reader.bit()?; // overscan
    }
    if reader.bit()? == 1 {
        reader.bits(4)?;
        if reader.bit()? == 1 {
            reader.bits(24)?; // color description
        }
    }
    if reader.bit()? == 1 {
        reader.ue()?; // chroma sample locations
        reader.ue()?;
    }
    reader.bits(3)?; // neutral chroma, field sequence, and frame field info
    if reader.bit()? == 1 {
        for _ in 0..4 {
            reader.ue()?; // default display window
        }
    }
    if reader.bit()? == 0 {
        return None;
    }
    let units = reader.bits(32)?;
    let scale = reader.bits(32)?;
    super::rounded_frame_rate(f64::from(scale) / f64::from(units))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct BitWriter {
        bits: Vec<u8>,
    }

    impl BitWriter {
        fn put(&mut self, value: u32, count: u32) -> &mut Self {
            for shift in (0..count).rev() {
                self.bits.push(u8::from((value >> shift) & 1 == 1));
            }
            self
        }

        fn ue(&mut self, value: u32) -> &mut Self {
            let coded = value + 1;
            let length = 32 - coded.leading_zeros();
            self.put(0, length - 1).put(coded, length)
        }

        fn ues(&mut self, values: &[u32]) -> &mut Self {
            for value in values {
                self.ue(*value);
            }
            self
        }

        fn bytes(&self) -> Vec<u8> {
            self.bits
                .chunks(8)
                .map(|chunk| {
                    chunk
                        .iter()
                        .enumerate()
                        .fold(0, |byte, (index, bit)| byte | (bit << (7 - index)))
                })
                .collect()
        }
    }

    /// Writes the fields up to the bit depths of a 1920x1080 stream that is
    /// coded as 1920x1088.
    fn write_picture(writer: &mut BitWriter, max_sub_layers: u32, bit_depth: u32) {
        writer.put(0, 4).put(max_sub_layers, 3).put(1, 1);
        writer.put(0, 32).put(0, 32).put(0, 32);
        if max_sub_layers > 0 {
            // The first layer has a profile and a level.
            writer.put(0b11, 2).put(0, 14);
            writer.put(0, 32).put(0, 32).put(0, 32);
        }
        writer.ues(&[0, 1, 1_920, 1_088]);
        writer.put(1, 1).ues(&[0, 0, 0, 4]);
        writer.ues(&[bit_depth - 8, bit_depth - 8]);
    }

    /// Writes an SPS that has every optional part before the VUI.
    fn full_sps() -> BitWriter {
        let mut writer = BitWriter::default();
        write_picture(&mut writer, 1, 10);
        writer.ue(4).put(1, 1).ues(&[4, 2, 0, 4, 2, 0]);
        writer.ues(&[0, 3, 0, 3, 0, 0]);
        // Scaling lists: one coded list for each size, then predicted lists.
        writer.put(0b11, 2);
        for size in 0..4_u32 {
            writer.put(1, 1);
            if size > 1 {
                writer.ue(0);
            }
            for _ in 0..(16_u32 << (2 * size)).min(64) {
                writer.ue(0);
            }
            for _ in 1..(if size == 3 { 2 } else { 6 }) {
                writer.put(0, 1).ue(0);
            }
        }
        writer.put(0b11, 2);
        writer.put(1, 1).put(0x77, 8).ues(&[0, 0]).put(0, 1);
        // Three reference sets: -1 -3 +2, then two predicted sets.
        writer.ue(3);
        writer
            .ues(&[2, 1, 0])
            .put(1, 1)
            .ue(1)
            .put(1, 1)
            .ue(1)
            .put(1, 1);
        // A delta of +1 gives 0 (removed), -2, +3, and +1.
        writer.put(1, 1).put(0, 1).ue(0).put(0b1111, 4);
        // A delta of -1 for the three pictures and the current picture. The
        // second picture is not used and not kept.
        writer.put(1, 1).put(1, 1).ue(0);
        writer.put(1, 1).put(0b00, 2).put(1, 1).put(0b01, 2);
        // Two long-term pictures.
        writer.put(1, 1).ue(2).put(0, 9).put(0, 9);
        writer.put(0b11, 2);
        writer
    }

    #[test]
    fn full_sps_gives_the_size_depth_and_rate() {
        let mut writer = full_sps();
        writer.put(1, 1);
        writer.put(1, 1).put(255, 8).put(0x0001_0001, 32);
        writer.put(0b10, 2);
        writer.put(1, 1).put(0, 4).put(1, 1).put(0, 24);
        writer.put(1, 1).ues(&[0, 0]);
        writer.put(0, 3).put(1, 1).ues(&[0, 0, 0, 0]);
        writer.put(1, 1).put(1_001, 32).put(60_000, 32);
        let sps = parse_hevc_sps(&writer.bytes()).unwrap();
        assert_eq!((sps.width, sps.height), (1_920, 1_080));
        assert_eq!(sps.bit_depth, Some(10));
        assert_eq!(sps.fps, Some(59.94));
    }

    #[test]
    fn encoder_sps_gives_the_size_depth_and_rate() {
        // The SPS of an 8-bit 1280x720 encode at 25 fps.
        let bytes = [
            0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03,
            0x00, 0x5d, 0xa0, 0x02, 0x80, 0x80, 0x2d, 0x16, 0x59, 0x59, 0xa4, 0x93, 0x95, 0xe0,
            0x2d, 0x01, 0x00, 0x00, 0x03, 0x00, 0x01, 0x00, 0x00, 0x03, 0x00, 0x19, 0x08, 0x00,
        ];
        let sps = parse_hevc_sps(&super::super::unescape(&bytes)).unwrap();
        assert_eq!((sps.width, sps.height), (1_280, 720));
        assert_eq!(sps.bit_depth, Some(8));
        assert_eq!(sps.fps, Some(25.0));
    }

    #[test]
    fn sps_without_timing_keeps_the_size() {
        let mut no_vui = full_sps();
        no_vui.put(0, 8);
        assert_eq!(parse_hevc_sps(&no_vui.bytes()).unwrap().fps, None);

        let mut no_timing = full_sps();
        no_timing.put(1, 1).put(0, 9);
        let sps = parse_hevc_sps(&no_timing.bytes()).unwrap();
        assert_eq!((sps.width, sps.height, sps.fps), (1_920, 1_080, None));
    }

    #[test]
    fn invalid_data_does_not_give_a_picture() {
        assert!(parse_hevc_sps(&[]).is_none());
        let mut zero_size = BitWriter::default();
        zero_size.put(0, 8).put(0, 32).put(0, 32).put(0, 32);
        zero_size.ues(&[0, 3]).put(0, 1).ues(&[0, 0]).put(0, 1);
        zero_size.ues(&[0, 0]);
        assert!(parse_hevc_sps(&zero_size.bytes()).is_none());

        // Too many reference sets or pictures end the search for the rate.
        for (sets, pictures) in [(65, 0), (1, 17)] {
            let mut writer = BitWriter::default();
            write_picture(&mut writer, 0, 8);
            writer.ue(4).put(0, 1).ues(&[4, 2, 0]);
            writer.ues(&[0, 3, 0, 3, 0, 0]).put(0, 4);
            writer.ues(&[sets, pictures, 0]).put(0, 32);
            let sps = parse_hevc_sps(&writer.bytes()).unwrap();
            assert_eq!((sps.bit_depth, sps.fps), (Some(8), None));
        }
    }
}
