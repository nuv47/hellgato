use std::{
    io::Write,
    process::{Command, Stdio},
};

use base64::{engine::general_purpose::STANDARD, Engine};
use image::{codecs::jpeg::JpegEncoder, RgbImage};
use serde_json::{json, Value};

fn make_jpeg(width: u32, height: u32) -> Vec<u8> {
    let mut bytes = Vec::new();
    JpegEncoder::new_with_quality(&mut bytes, 85)
        .encode_image(&RgbImage::new(width, height))
        .unwrap();
    bytes
}

#[test]
fn describe_reports_all_profiles_without_usb() {
    for (profile, expected_id, keys, dials, width, height) in [
        ("xl", "mirabox-n1-xl", 32, 0, 372, 768),
        ("mk2", "mirabox-n1-mk2", 15, 0, 372, 688),
        ("plus", "mirabox-n1-plus", 10, 4, 372, 572),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_HellgatoMiraboxN1Worker"))
            .args(["--profile", profile, "--describe"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let desc: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(desc["adapterId"], expected_id);
        assert_eq!(desc["capabilities"]["keys"], keys);
        assert_eq!(desc["capabilities"]["dials"], dials);
        assert_eq!(desc["capabilities"]["usbOutput"], "compatibility-regions");
        assert_eq!(desc["layout"]["width"], width);
        assert_eq!(desc["layout"]["height"], height);
    }
}

#[test]
fn fake_process_completes_full_lifecycle_for_all_profiles() {
    for (profile, device_id, width, height) in [
        ("xl", "fake-mirabox-n1-xl", 372, 768),
        ("mk2", "fake-mirabox-n1-mk2", 372, 688),
        ("plus", "fake-mirabox-n1-plus", 372, 572),
    ] {
        let mut child = Command::new(env!("CARGO_BIN_EXE_HellgatoMiraboxN1Worker"))
            .args(["--profile", profile, "--fake"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();

        let jpeg = make_jpeg(width, height);
        let requests = [
            json!({"id": 1, "method": "discover"}),
            json!({"id": 2, "method": "open", "params": {"deviceId": device_id, "generation": 5, "sessionId": "n1-test"}}),
            json!({"id": 3, "method": "frame", "params": {"jpeg": STANDARD.encode(&jpeg), "width": width, "height": height, "generation": 5}}),
            json!({"id": 4, "method": "control", "params": {"control": "brightness", "value": 75, "generation": 5}}),
            json!({"id": 5, "method": "close"}),
        ];

        let mut input = child.stdin.take().unwrap();
        for request in requests {
            writeln!(input, "{request}").unwrap();
        }
        drop(input);

        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );

        let messages: Vec<Value> = String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(messages.len(), 6);
        assert_eq!(messages[0]["event"], "ready");
        assert_eq!(messages[0]["simulation"], true);
        assert_eq!(messages[1]["result"]["devices"][0]["id"], device_id);
        assert_eq!(messages[2]["result"]["status"], "open");
        assert_eq!(messages[2]["result"]["generation"], 5);
        assert_eq!(messages[3]["result"]["status"], "applied");
        assert_eq!(messages[4]["result"]["status"], "applied");
        assert_eq!(messages[5]["result"]["status"], "closed");
    }
}
