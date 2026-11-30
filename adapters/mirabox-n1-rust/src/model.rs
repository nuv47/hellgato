use std::sync::OnceLock;

use mirajazz::{
    device::DeviceQuery,
    types::{ImageFormat, ImageMirroring, ImageMode, ImageRotation},
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::MAX_FRAME_BYTES;

/// Physical Mirabox N1 hardware dimensions.
pub const KEY_ROWS: usize = 5;
pub const KEY_COLS: usize = 3;
pub const PHYSICAL_KEY_COUNT: usize = KEY_ROWS * KEY_COLS; // 15 LCD keys
pub const PHYSICAL_ENCODER_COUNT: usize = 3; // button A, button B, knob
pub const STRIP_SLOT_COUNT: usize = 3; // indices 15, 16, 17

/// Vendor HID interface exposed by Mirabox N1 units.
pub const USAGE_PAGE: u16 = 65440;
pub const USAGE_ID: u16 = 1;

/// Mirajazz v3 protocol (1024-byte HID output reports, unique serial).
pub const PROTOCOL_VERSION: usize = 3;

/// Mode value that switches the N1 from its built-in numpad layer into PC image mode.
pub const IMAGE_MODE: u8 = 3;

/// Supported Mirabox N1 USB VID/PID variants (from opendeck-mirabox-n1).
pub struct UsbSpec {
    pub vid: u16,
    pub pid: u16,
}

pub const USB_SPECS: &[UsbSpec] = &[
    UsbSpec {
        vid: 0x6603,
        pid: 0x1000,
    },
    UsbSpec {
        vid: 0x0300,
        pid: 0x3007,
    },
];

pub const QUERIES: [DeviceQuery; USB_SPECS.len()] = {
    const SEED: DeviceQuery = DeviceQuery::new(USAGE_PAGE, USAGE_ID, 0, 0);
    let mut queries = [SEED; USB_SPECS.len()];
    let mut i = 0;
    while i < USB_SPECS.len() {
        queries[i] = DeviceQuery::new(USAGE_PAGE, USAGE_ID, USB_SPECS[i].vid, USB_SPECS[i].pid);
        i += 1;
    }
    queries
};

pub fn is_supported_vid_pid(vid: u16, pid: u16) -> bool {
    USB_SPECS
        .iter()
        .any(|spec| spec.vid == vid && spec.pid == pid)
}

/// Key LCD image format verified on hardware: 108x104 upright JPEG.
pub fn key_image_format() -> ImageFormat {
    ImageFormat {
        mode: ImageMode::JPEG,
        size: (108, 104),
        rotation: ImageRotation::Rot0,
        mirror: ImageMirroring::None,
    }
}

/// Top screen-strip segment image format verified on hardware: 80x80 upright JPEG.
pub fn strip_image_format() -> ImageFormat {
    ImageFormat {
        mode: ImageMode::JPEG,
        size: (80, 80),
        rotation: ImageRotation::Rot0,
        mirror: ImageMirroring::None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Profile {
    /// Emulates a 15-key Stream Deck MK.2 so all 15 N1 LCD keys are usable natively.
    Mk2,
    /// Emulates a Stream Deck + so the knob, 2 extra buttons, and 3 top strip LCDs work natively.
    Plus,
    Xl,
}

static PROFILE: OnceLock<Profile> = OnceLock::new();

pub fn current() -> Profile {
    *PROFILE.get().unwrap_or(&Profile::Mk2)
}

pub fn select(name: &str) -> Result<(), String> {
    let profile = match name {
        "mk2" | "15key" => Profile::Mk2,
        "plus" | "knob" => Profile::Plus,
        "xl" | "32key" | "unified" => Profile::Xl,
        _ => return Err("Unknown Mirabox N1 profile (use 'mk2', 'plus', or 'xl')".into()),
    };
    PROFILE
        .set(profile)
        .map_err(|_| "Mirabox N1 profile already configured".into())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HardwareRegion {
    pub device_index: u8,
    pub rect: [u32; 4],
    pub target_width: u32,
    pub target_height: u32,
    pub is_strip: bool,
}

impl Profile {
    pub fn adapter_id(self) -> &'static str {
        match self {
            Self::Mk2 => "mirabox-n1-mk2",
            Self::Plus => "mirabox-n1-plus",
            Self::Xl => "mirabox-n1-xl",
        }
    }

    pub fn model_id(self) -> &'static str {
        match self {
            Self::Mk2 => "mirabox-n1-mk2",
            Self::Plus => "mirabox-n1-plus",
            Self::Xl => "mirabox-n1-xl",
        }
    }

    pub fn display_name(self, simulation: bool) -> &'static str {
        match (self, simulation) {
            (Self::Xl, false) => "Mirabox N1 (32-Key Unified)",
            (Self::Xl, true) => "Simulated Mirabox N1 (32-Key Unified)",
            (Self::Mk2, false) => "Mirabox N1 (15-Key)",
            (Self::Mk2, true) => "Simulated Mirabox N1 (15-Key)",
            (Self::Plus, false) => "Mirabox N1 (Knob + Strip)",
            (Self::Plus, true) => "Simulated Mirabox N1 (Knob + Strip)",
        }
    }

    pub fn fake_device_id(self) -> &'static str {
        match self {
            Self::Mk2 => "fake-mirabox-n1-mk2",
            Self::Plus => "fake-mirabox-n1-plus",
            Self::Xl => "fake-mirabox-n1-xl",
        }
    }

    pub fn canvas(self) -> (u32, u32) {
        match self {
            // 3 columns of 108px + 12px gaps/margins = 372px wide.
            // Top strip (y=12..92) + 5 rows of 104px + 12px gaps = 688px tall.
            Self::Mk2 => (372, 688),
            // Top strip (y=12..92, 320px wide for 4x80px Stream Deck+ slots) + 4 rows (10 keys) = 572px tall.
            Self::Plus => (372, 572),
            Self::Xl => (372, 768),
        }
    }

    pub fn key_count(self) -> usize {
        match self {
            Self::Mk2 => 15,
            Self::Plus => 10,
            Self::Xl => 32,
        }
    }

    pub fn dial_count(self) -> usize {
        match self {
            Self::Mk2 | Self::Xl => 0,
            Self::Plus => 4,
        }
    }

    pub fn key_source_size(self) -> (u32, u32) {
        match self {
            Self::Mk2 => (72, 72),
            Self::Plus => (120, 120),
            Self::Xl => (96, 96),
        }
    }

    pub fn hardware_regions(self) -> Vec<HardwareRegion> {
        let key_count = self.key_count().min(PHYSICAL_KEY_COUNT);
        let mut regions = Vec::with_capacity(key_count + STRIP_SLOT_COUNT);
        for index in 0..key_count {
            let col = (index % KEY_COLS) as u32;
            let row = (index / KEY_COLS) as u32;
            regions.push(HardwareRegion {
                device_index: index as u8,
                rect: [12 + col * 120, 108 + row * 116, 108, 104],
                target_width: 108,
                target_height: 104,
                is_strip: false,
            });
        }
        let spacing = if self == Self::Plus { 80 } else { 120 };
        for slot in 0..STRIP_SLOT_COUNT {
            regions.push(HardwareRegion {
                device_index: (PHYSICAL_KEY_COUNT + slot) as u8,
                rect: [26 + slot as u32 * spacing, 12, 80, 80],
                target_width: 80,
                target_height: 80,
                is_strip: true,
            });
        }
        regions
    }
}

pub fn descriptor_for(profile: Profile) -> Value {
    let (width, height) = profile.canvas();
    let (source_w, source_h) = profile.key_source_size();
    let key = |index: u8, rect: [u32; 4]| {
        json!({
            "id": format!("key:{index}"),
            "rect": rect,
            "sourceWidth": source_w,
            "sourceHeight": source_h,
        })
    };
    let mut keys: Vec<_> = profile
        .hardware_regions()
        .into_iter()
        .filter(|region| !region.is_strip || profile == Profile::Xl)
        .map(|region| key(region.device_index, region.rect))
        .collect();
    if profile == Profile::Xl {
        keys.extend([key(18, [72, 692, 96, 64]), key(19, [204, 692, 96, 64])]);
    }

    let mut layout = json!({
        "width": width,
        "height": height,
        "rotation": 0,
        "keys": keys,
    });

    match profile {
        Profile::Xl => {}
        Profile::Mk2 => {
            layout["screens"] = json!([[26, 12, 80, 80], [146, 12, 80, 80], [266, 12, 80, 80],]);
        }
        Profile::Plus => {
            layout["strip"] = json!({
                "x": 26,
                "y": 12,
                "width": 320,
                "height": 80,
                "logicalWidth": 800,
                "logicalHeight": 100,
            });
            layout["dials"] = json!([[66, 616], [186, 616], [306, 616],]);
        }
    }

    let mut capabilities = json!({
        "keys": profile.key_count(),
        "dials": profile.dial_count(),
        "touch": profile == Profile::Plus,
        "fullFrameOnly": true,
        "hardwareFullFrame": false,
        "usbOutput": "compatibility-regions",
        "width": width,
        "height": height,
        "maxFrameBytes": MAX_FRAME_BYTES,
        "format": "jpeg",
        "verification": "native-submission-unconfirmed",
    });

    if profile == Profile::Plus {
        capabilities["dialPress"] = json!("native");
        capabilities["dialRelease"] = json!("native");
    } else {
        capabilities["dialPress"] = json!("unsupported");
        capabilities["dialRelease"] = json!("unavailable");
    }

    json!({
        "adapterId": profile.adapter_id(),
        "modelId": profile.model_id(),
        "protocolVersion": 1,
        "beta": true,
        "hardwareVerified": false,
        "layout": layout,
        "capabilities": capabilities,
    })
}

pub fn device_descriptor_for(
    profile: Profile,
    id: &str,
    firmware: &str,
    simulation: bool,
) -> Value {
    let (width, height) = profile.canvas();
    let (source_w, source_h) = profile.key_source_size();

    let mut displays: Vec<Value> = (0..profile.key_count())
        .map(|index| {
            json!({
                "id": format!("key:{index}"),
                "width": source_w,
                "height": source_h,
                "format": "jpeg",
                "partial": false,
            })
        })
        .collect();

    if profile == Profile::Plus {
        displays.push(json!({
            "id": "touch",
            "width": 800,
            "height": 100,
            "format": "jpeg",
            "partial": true,
        }));
    }

    displays.push(json!({
        "id": "lcd",
        "width": width,
        "height": height,
        "format": "jpeg",
        "partial": false,
    }));

    let mut capabilities = json!({
        "keys": profile.key_count(),
        "dials": profile.dial_count(),
        "touch": if profile == Profile::Plus { json!({"width": 800, "height": 100}) } else { Value::Null },
        "displays": displays,
        "dialPress": if profile == Profile::Plus { "native" } else { "unsupported" },
        "dialRelease": if profile == Profile::Plus { "native" } else { "unavailable" },
        "features": {
            "brightness": { "status": "native" },
            "sleep": { "status": "emulated" },
            "wake": { "status": "native" },
            "keyRelease": { "status": "native" },
        }
    });

    if profile == Profile::Xl {
        capabilities["features"]["knobRotateKeys"] = json!({ "status": "emulated" });
    }
    if profile == Profile::Mk2 {
        capabilities["features"]["localKnobBrightness"] = json!({ "status": "native" });
    }

    json!({
        "id": id,
        "adapterId": profile.adapter_id(),
        "modelId": profile.model_id(),
        "displayName": profile.display_name(simulation),
        "firmware": firmware,
        "capabilities": capabilities,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layouts_stay_in_bounds_and_never_overlap() {
        for profile in [Profile::Mk2, Profile::Plus, Profile::Xl] {
            let desc = descriptor_for(profile);
            let width = desc["layout"]["width"].as_u64().unwrap();
            let height = desc["layout"]["height"].as_u64().unwrap();
            let mut rects: Vec<[u64; 4]> = Vec::new();
            if let Some(strip) = desc["layout"].get("strip") {
                let r = [
                    strip["x"].as_u64().unwrap(),
                    strip["y"].as_u64().unwrap(),
                    strip["width"].as_u64().unwrap(),
                    strip["height"].as_u64().unwrap(),
                ];
                assert!(r[0] + r[2] <= width && r[1] + r[3] <= height);
                rects.push(r);
            }
            for key in desc["layout"]["keys"].as_array().unwrap() {
                let arr = key["rect"].as_array().unwrap();
                let r = [
                    arr[0].as_u64().unwrap(),
                    arr[1].as_u64().unwrap(),
                    arr[2].as_u64().unwrap(),
                    arr[3].as_u64().unwrap(),
                ];
                assert!(r[0] + r[2] <= width && r[1] + r[3] <= height);
                for other in &rects {
                    let overlaps = r[0] < other[0] + other[2]
                        && r[0] + r[2] > other[0]
                        && r[1] < other[1] + other[3]
                        && r[1] + r[3] > other[1];
                    assert!(!overlaps, "overlap between {r:?} and {other:?}");
                }
                rects.push(r);
            }
            let regions = profile.hardware_regions();
            assert_eq!(
                regions.len(),
                if profile == Profile::Plus { 13 } else { 18 }
            );
            for (i, region) in regions.iter().enumerate() {
                let [x, y, w, h] = region.rect;
                for other in &regions[..i] {
                    let [ox, oy, ow, oh] = other.rect;
                    assert!(x + w <= ox || ox + ow <= x || y + h <= oy || oy + oh <= y);
                    assert_ne!(region.device_index, other.device_index);
                }
                assert!(u64::from(region.rect[0] + region.rect[2]) <= width);
                assert!(u64::from(region.rect[1] + region.rect[3]) <= height);
            }
        }
    }

    #[test]
    fn xl_separates_host_keys_from_mapped_controls_and_lcd_outputs() {
        let desc = descriptor_for(Profile::Xl);
        let layout = &desc["layout"];
        assert_eq!(layout["keys"].as_array().unwrap().len(), 20);
        for (i, key) in layout["keys"].as_array().unwrap().iter().enumerate() {
            assert_eq!(key["id"], format!("key:{i}"));
            assert_eq!(
                (key["sourceWidth"].as_u64(), key["sourceHeight"].as_u64()),
                (Some(96), Some(96))
            );
        }
        for name in ["strip", "screens", "dials"] {
            assert!(layout.get(name).is_none());
        }
        assert_eq!(layout["keys"][17]["rect"], json!([266, 12, 80, 80]));
        assert_eq!(layout["keys"][18]["rect"], json!([72, 692, 96, 64]));
        assert_eq!(layout["keys"][19]["rect"], json!([204, 692, 96, 64]));
        let device = device_descriptor_for(Profile::Xl, "test", "test", true);
        let caps = &device["capabilities"];
        assert!(caps["touch"].is_null());
        assert_eq!(caps["displays"].as_array().unwrap().len(), 33);
        for i in 0..32 {
            assert_eq!(
                caps["displays"][i],
                json!({
                    "id": format!("key:{i}"), "width": 96, "height": 96, "format": "jpeg", "partial": false
                })
            );
        }
        assert_eq!(caps["displays"][32]["id"], "lcd");
        assert_eq!(caps["features"]["knobRotateKeys"]["status"], "emulated");
    }

    #[test]
    fn recognizes_both_known_n1_vid_pid_pairs() {
        assert!(is_supported_vid_pid(0x6603, 0x1000));
        assert!(is_supported_vid_pid(0x0300, 0x3007));
        assert!(!is_supported_vid_pid(0x5548, 0x1021));
    }
}
