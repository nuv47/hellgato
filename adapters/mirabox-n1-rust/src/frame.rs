use std::{collections::BTreeMap, io::Cursor};

use base64::{engine::general_purpose::STANDARD, Engine};
use image::{DynamicImage, ImageFormat, ImageReader, Limits, RgbImage};
use mirajazz::types::ImageFormat as MirajazzImageFormat;
use sha2::{Digest, Sha256};

use crate::{
    model::{self, Profile},
    AdapterError, Result, MAX_FRAME_BYTES,
};

pub fn decode_frame(encoded: &str, width: u64, height: u64, profile: Profile) -> Result<Vec<u8>> {
    let expected = profile.canvas();
    if width != u64::from(expected.0)
        || height != u64::from(expected.1)
        || encoded.len() > MAX_FRAME_BYTES.div_ceil(3) * 4
    {
        return Err(AdapterError::new(
            "ERR_FRAME",
            format!(
                "Only complete {}x{} JPEG frames are accepted",
                expected.0, expected.1
            ),
        ));
    }
    let bytes = STANDARD
        .decode(encoded)
        .map_err(|_| AdapterError::new("ERR_FRAME", "Invalid canonical base64"))?;
    if bytes.is_empty() || bytes.len() > MAX_FRAME_BYTES || STANDARD.encode(&bytes) != encoded {
        return Err(AdapterError::new(
            "ERR_FRAME",
            "Invalid frame byte count or base64 encoding",
        ));
    }
    validate_jpeg(&bytes, expected)?;
    Ok(bytes)
}

pub fn validate_jpeg(bytes: &[u8], expected: (u32, u32)) -> Result<()> {
    let invalid = || {
        AdapterError::new(
            "ERR_FRAME",
            format!(
                "Expected one baseline RGB JPEG of exactly {}x{} pixels",
                expected.0, expected.1
            ),
        )
    };
    if bytes.len() > MAX_FRAME_BYTES
        || !bytes.starts_with(&[0xff, 0xd8])
        || !bytes.ends_with(&[0xff, 0xd9])
    {
        return Err(invalid());
    }
    let mut offset = 2;
    let mut found = false;
    while offset + 1 < bytes.len() {
        if bytes[offset] != 0xff {
            return Err(invalid());
        }
        while offset < bytes.len() && bytes[offset] == 0xff {
            offset += 1;
        }
        let marker = *bytes.get(offset).ok_or_else(invalid)?;
        offset += 1;
        if marker == 0xda {
            break;
        }
        if marker == 0xd9 || marker == 0x00 || (0xd0..=0xd8).contains(&marker) {
            return Err(invalid());
        }
        let length = u16::from_be_bytes([
            *bytes.get(offset).ok_or_else(invalid)?,
            *bytes.get(offset + 1).ok_or_else(invalid)?,
        ]) as usize;
        if length < 2 || offset + length > bytes.len() {
            return Err(invalid());
        }
        if (0xc0..=0xcf).contains(&marker) && ![0xc4, 0xc8, 0xcc].contains(&marker) {
            if marker != 0xc0 || found || length < 8 {
                return Err(invalid());
            }
            let precision = bytes[offset + 2];
            let height = u16::from_be_bytes([bytes[offset + 3], bytes[offset + 4]]);
            let width = u16::from_be_bytes([bytes[offset + 5], bytes[offset + 6]]);
            if precision != 8
                || u32::from(width) != expected.0
                || u32::from(height) != expected.1
                || bytes[offset + 7] != 3
            {
                return Err(invalid());
            }
            found = true;
        }
        offset += length;
    }
    if !found {
        return Err(invalid());
    }
    let mut reader = ImageReader::with_format(Cursor::new(bytes), ImageFormat::Jpeg);
    let mut limits = Limits::default();
    limits.max_image_width = Some(expected.0);
    limits.max_image_height = Some(expected.1);
    limits.max_alloc = Some(8 * 1024 * 1024);
    reader.limits(limits);
    let decoded = reader.decode().map_err(|_| invalid())?;
    if (decoded.width(), decoded.height()) != expected {
        return Err(invalid());
    }
    Ok(())
}

#[derive(Clone)]
pub struct TileUpdate {
    pub device_index: u8,
    pub format: MirajazzImageFormat,
    pub image: DynamicImage,
}

#[derive(Default)]
pub struct TileCache {
    tiles: BTreeMap<u8, ([u8; 32], TileUpdate)>,
}

impl TileCache {
    pub fn clear(&mut self) {
        self.tiles.clear();
    }

    pub fn snapshot_tiles(&self) -> Vec<TileUpdate> {
        self.tiles.values().map(|(_, tile)| tile.clone()).collect()
    }

    /// Crops the full canvas JPEG into N1 key/strip tiles and returns only tiles whose pixels changed.
    pub fn extract_changed(&mut self, jpeg: &[u8], profile: Profile) -> Result<Vec<TileUpdate>> {
        let decoded = image::load_from_memory_with_format(jpeg, ImageFormat::Jpeg)
            .map_err(|error| AdapterError::new("ERR_FRAME", error.to_string()))?
            .to_rgb8();
        if (decoded.width(), decoded.height()) != profile.canvas() {
            return Err(AdapterError::new(
                "ERR_FRAME",
                "Frame dimensions do not match active Mirabox N1 profile",
            ));
        }
        let mut updates = Vec::new();
        for region in profile.hardware_regions() {
            let cropped: RgbImage = image::imageops::crop_imm(
                &decoded,
                region.rect[0],
                region.rect[1],
                region.rect[2],
                region.rect[3],
            )
            .to_image();
            let tile = if (cropped.width(), cropped.height())
                == (region.target_width, region.target_height)
            {
                cropped
            } else {
                image::imageops::resize(
                    &cropped,
                    region.target_width,
                    region.target_height,
                    image::imageops::FilterType::Triangle,
                )
            };
            let digest: [u8; 32] = Sha256::digest(tile.as_raw()).into();
            if self
                .tiles
                .get(&region.device_index)
                .is_some_and(|(hash, _)| hash == &digest)
            {
                continue;
            }
            let format = if region.is_strip {
                model::strip_image_format()
            } else {
                model::key_image_format()
            };
            let update = TileUpdate {
                device_index: region.device_index,
                format,
                image: DynamicImage::ImageRgb8(tile),
            };
            self.tiles
                .insert(region.device_index, (digest, update.clone()));
            updates.push(update);
        }
        Ok(updates)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{codecs::jpeg::JpegEncoder, Rgb};

    fn make_jpeg(image: &RgbImage) -> Vec<u8> {
        let mut bytes = Vec::new();
        JpegEncoder::new_with_quality(&mut bytes, 90)
            .encode_image(image)
            .unwrap();
        bytes
    }

    #[test]
    fn validates_profile_canvas_and_rejects_mismatched_dimensions() {
        for profile in [Profile::Mk2, Profile::Plus, Profile::Xl] {
            let (w, h) = profile.canvas();
            let bytes = make_jpeg(&RgbImage::new(w, h));
            assert_eq!(
                decode_frame(
                    &STANDARD.encode(&bytes),
                    u64::from(w),
                    u64::from(h),
                    profile
                )
                .unwrap(),
                bytes
            );
            assert!(decode_frame(
                &STANDARD.encode(&make_jpeg(&RgbImage::new(100, 100))),
                u64::from(w),
                u64::from(h),
                profile
            )
            .is_err());
        }
    }

    #[test]
    fn tile_cache_emits_only_changed_regions() {
        let (w, h) = Profile::Mk2.canvas();
        let mut canvas = RgbImage::new(w, h);
        let first = make_jpeg(&canvas);
        let mut cache = TileCache::default();

        // First frame sends all 15 keys + 3 strip segments.
        let initial = cache.extract_changed(&first, Profile::Mk2).unwrap();
        assert_eq!(initial.len(), 18);
        assert_eq!(initial[0].device_index, 0);
        assert_eq!(initial[0].format.size, (108, 104));
        assert_eq!(initial[15].device_index, 15);
        assert_eq!(initial[15].format.size, (80, 80));

        // Identical frame sends nothing.
        let unchanged = cache.extract_changed(&first, Profile::Mk2).unwrap();
        assert!(unchanged.is_empty());

        // Paint only key 0 (rect [12, 108, 108, 104]).
        for y in 120..160 {
            for x in 24..64 {
                canvas.put_pixel(x, y, Rgb([240, 40, 40]));
            }
        }
        let second = make_jpeg(&canvas);
        let diff = cache.extract_changed(&second, Profile::Mk2).unwrap();
        assert_eq!(diff.len(), 1);
        assert_eq!(diff[0].device_index, 0);

        // Clearing cache forces full refresh on wake.
        cache.clear();
        let refreshed = cache.extract_changed(&second, Profile::Mk2).unwrap();
        assert_eq!(refreshed.len(), 18);
    }

    #[test]
    fn xl_replays_lcd_tiles_and_ignores_rotation_key_artwork() {
        let mut canvas = RgbImage::new(372, 768);
        let mut cache = TileCache::default();
        let initial = cache
            .extract_changed(&make_jpeg(&canvas), Profile::Xl)
            .unwrap();
        assert_eq!(initial.len(), 18);
        for y in 692..756 {
            for x in 72..168 {
                canvas.put_pixel(x, y, Rgb([200, 50, 70]));
            }
        }
        assert!(cache
            .extract_changed(&make_jpeg(&canvas), Profile::Xl)
            .unwrap()
            .is_empty());
        let replay = cache.snapshot_tiles();
        assert_eq!(replay.len(), initial.len());
        for (i, tile) in replay.into_iter().enumerate() {
            assert_eq!(usize::from(tile.device_index), i);
            assert_eq!(tile.format.size, if i < 15 { (108, 104) } else { (80, 80) });
            assert_eq!(tile.image, initial[i].image);
        }
    }
}
