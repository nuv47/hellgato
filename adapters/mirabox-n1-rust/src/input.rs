use mirajazz::{error::MirajazzError, state::DeviceStateUpdate, types::DeviceInput};
use serde_json::{json, Value};

use crate::model::{Profile, PHYSICAL_ENCODER_COUNT, PHYSICAL_KEY_COUNT};

// Physical encoder row layout on Mirabox N1 (left to right):
//   0 = extra button A (0x1e, press/release)
//   1 = extra button B (0x1f, press/release)
//   2 = rotary knob    (0x32 left / 0x33 right, 0x23 press/release)
pub const ENC_BUTTON_A: usize = 0;
pub const ENC_BUTTON_B: usize = 1;
pub const ENC_KNOB: usize = 2;

/// Raw HID input decoder passed directly to `mirajazz::device::Device::get_reader`.
/// Derived from hardware-verified mappings in opendeck-mirabox-n1.
pub fn process_raw_input(input: u8, state: u8) -> Result<DeviceInput, MirajazzError> {
    match input {
        0x01..=0x0f => {
            let key = (input as usize) - 1;
            if key >= PHYSICAL_KEY_COUNT {
                return Err(MirajazzError::BadData);
            }
            let mut states = vec![false; PHYSICAL_KEY_COUNT];
            states[key] = state != 0;
            Ok(DeviceInput::ButtonStateChange(states))
        }
        0x32 | 0x33 => {
            let mut values = vec![0i8; PHYSICAL_ENCODER_COUNT];
            values[ENC_KNOB] = if input == 0x32 { -1 } else { 1 };
            Ok(DeviceInput::EncoderTwist(values))
        }
        0x23 => encoder_press(ENC_KNOB, state),
        0x1e => encoder_press(ENC_BUTTON_A, state),
        0x1f => encoder_press(ENC_BUTTON_B, state),
        // Boot handshake noise (0xcc / 0xaa) and unknown codes: non-fatal ignore.
        _ => Err(MirajazzError::BadData),
    }
}

fn encoder_press(encoder: usize, state: u8) -> Result<DeviceInput, MirajazzError> {
    // Boot handshake emits 0x23 with state=2; ignore anything outside 0/1.
    if state > 1 {
        return Err(MirajazzError::BadData);
    }
    let mut states = vec![false; PHYSICAL_ENCODER_COUNT];
    states[encoder] = state != 0;
    Ok(DeviceInput::EncoderStateChange(states))
}

#[derive(Debug, PartialEq)]
pub enum TranslatedInput {
    /// Forward as a Hellgato `input` JSONL event.
    Event(Value),
    /// In MK.2 mode (where Stream Deck has no dial slots), twist adjusts local N1 brightness.
    LocalBrightnessDelta(i8),
}

pub fn translate_update(update: DeviceStateUpdate, profile: Profile) -> Option<TranslatedInput> {
    match (profile, update) {
        (Profile::Mk2, DeviceStateUpdate::ButtonDown(key)) if (key as usize) < 15 => Some(
            TranslatedInput::Event(json!({ "type": "key", "index": key, "state": "down" })),
        ),
        (Profile::Mk2, DeviceStateUpdate::ButtonUp(key)) if (key as usize) < 15 => Some(
            TranslatedInput::Event(json!({ "type": "key", "index": key, "state": "up" })),
        ),
        (Profile::Mk2, DeviceStateUpdate::EncoderTwist(enc, delta))
            if (enc as usize) == ENC_KNOB && delta != 0 =>
        {
            Some(TranslatedInput::LocalBrightnessDelta(
                delta.saturating_mul(5),
            ))
        }
        (Profile::Mk2, _) => None,

        (Profile::Plus, DeviceStateUpdate::ButtonDown(key)) if (key as usize) < 10 => Some(
            TranslatedInput::Event(json!({ "type": "key", "index": key, "state": "down" })),
        ),
        (Profile::Plus, DeviceStateUpdate::ButtonUp(key)) if (key as usize) < 10 => Some(
            TranslatedInput::Event(json!({ "type": "key", "index": key, "state": "up" })),
        ),
        (Profile::Plus, DeviceStateUpdate::EncoderTwist(enc, delta))
            if (enc as usize) < PHYSICAL_ENCODER_COUNT && delta != 0 =>
        {
            Some(TranslatedInput::Event(json!({
                "type": "dial",
                "kind": "rotate",
                "index": enc,
                "delta": delta,
            })))
        }
        (Profile::Plus, DeviceStateUpdate::EncoderDown(enc))
            if (enc as usize) < PHYSICAL_ENCODER_COUNT =>
        {
            Some(TranslatedInput::Event(json!({
                "type": "dial",
                "kind": "press",
                "index": enc,
                "state": "down",
            })))
        }
        (Profile::Plus, DeviceStateUpdate::EncoderUp(enc))
            if (enc as usize) < PHYSICAL_ENCODER_COUNT =>
        {
            Some(TranslatedInput::Event(json!({
                "type": "dial",
                "kind": "press",
                "index": enc,
                "state": "up",
            })))
        }
        (Profile::Plus, _) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_keys_knob_and_ignores_boot_handshake_noise() {
        assert!(matches!(
            process_raw_input(0x01, 1).unwrap(),
            DeviceInput::ButtonStateChange(states) if states[0] && states.len() == 15
        ));
        assert!(matches!(
            process_raw_input(0x0f, 0).unwrap(),
            DeviceInput::ButtonStateChange(states) if !states[14]
        ));
        assert!(matches!(
            process_raw_input(0x32, 0).unwrap(),
            DeviceInput::EncoderTwist(vals) if vals == vec![0, 0, -1]
        ));
        assert!(matches!(
            process_raw_input(0x33, 0).unwrap(),
            DeviceInput::EncoderTwist(vals) if vals == vec![0, 0, 1]
        ));
        assert!(matches!(
            process_raw_input(0x1e, 1).unwrap(),
            DeviceInput::EncoderStateChange(states) if states == vec![true, false, false]
        ));
        assert!(matches!(
            process_raw_input(0x23, 1).unwrap(),
            DeviceInput::EncoderStateChange(states) if states == vec![false, false, true]
        ));
        // Boot handshake noise must be ignored.
        assert!(process_raw_input(0x23, 2).is_err());
        assert!(process_raw_input(0xcc, 0).is_err());
        assert!(process_raw_input(0xaa, 0).is_err());
    }

    #[test]
    fn translates_updates_per_profile() {
        assert_eq!(
            translate_update(DeviceStateUpdate::ButtonDown(14), Profile::Mk2),
            Some(TranslatedInput::Event(
                json!({"type": "key", "index": 14, "state": "down"})
            ))
        );
        assert_eq!(
            translate_update(DeviceStateUpdate::ButtonDown(14), Profile::Plus),
            None
        );
        assert_eq!(
            translate_update(DeviceStateUpdate::EncoderTwist(2, 1), Profile::Mk2),
            Some(TranslatedInput::LocalBrightnessDelta(5))
        );
        assert_eq!(
            translate_update(DeviceStateUpdate::EncoderTwist(2, -1), Profile::Plus),
            Some(TranslatedInput::Event(
                json!({"type": "dial", "kind": "rotate", "index": 2, "delta": -1})
            ))
        );
        assert_eq!(
            translate_update(DeviceStateUpdate::EncoderDown(0), Profile::Plus),
            Some(TranslatedInput::Event(
                json!({"type": "dial", "kind": "press", "index": 0, "state": "down"})
            ))
        );
    }
}
