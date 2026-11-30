use std::{io, time::Duration};

use base64::{engine::general_purpose::STANDARD, Engine};
use image::{codecs::bmp::BmpEncoder, DynamicImage, ExtendedColorType, ImageFormat, ImageReader};
use mirajazz::state::DeviceStateUpdate;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

use super::HubControl;
use crate::{frame::TileUpdate, model::Profile};

pub(super) const MAGIC: &str = "hellgato-n1-hub-v1";
const MAX_HUB_LINE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
pub(super) enum Request {
    Probe {
        device_id: String,
        nonce: [u8; 32],
    },
    Hello {
        magic: String,
        secret: String,
        device_id: String,
        profile: Profile,
        brightness: u8,
    },
    SubmitTiles {
        tiles: Vec<WireTile>,
    },
    Control {
        command: HubControl,
    },
    Goodbye,
}

#[derive(Serialize, Deserialize)]
pub(super) enum Reply {
    Proof { proof: [u8; 32] },
    Welcome { firmware: String },
    Rejected { code: String, message: String },
    Input { update: SerializableUpdate },
    MasterClosing,
    HardwareDisconnected { reason: String },
}

// Authenticate the listener before sending the reusable Hello credential to a candidate port.
pub(super) fn proof(secret: &str, device_id: &str, nonce: &[u8; 32]) -> [u8; 32] {
    Sha256::new()
        .chain_update(MAGIC)
        .chain_update(secret)
        .chain_update(device_id)
        .chain_update(nonce)
        .finalize()
        .into()
}

#[derive(Serialize, Deserialize)]
pub(super) enum SerializableUpdate {
    ButtonDown(u8),
    ButtonUp(u8),
    EncoderTwist(u8, i8),
    EncoderDown(u8),
    EncoderUp(u8),
}

impl From<DeviceStateUpdate> for SerializableUpdate {
    fn from(update: DeviceStateUpdate) -> Self {
        use DeviceStateUpdate::*;
        match update {
            ButtonDown(k) => Self::ButtonDown(k),
            ButtonUp(k) => Self::ButtonUp(k),
            EncoderDown(e) => Self::EncoderDown(e),
            EncoderUp(e) => Self::EncoderUp(e),
            EncoderTwist(e, d) => Self::EncoderTwist(e, d),
        }
    }
}

impl From<SerializableUpdate> for DeviceStateUpdate {
    fn from(update: SerializableUpdate) -> Self {
        use SerializableUpdate::*;
        match update {
            ButtonDown(k) => Self::ButtonDown(k),
            ButtonUp(k) => Self::ButtonUp(k),
            EncoderDown(e) => Self::EncoderDown(e),
            EncoderUp(e) => Self::EncoderUp(e),
            EncoderTwist(e, d) => Self::EncoderTwist(e, d),
        }
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct WireTile {
    device_index: u8,
    is_strip: bool,
    bmp_base64: String,
}

impl WireTile {
    pub(super) fn encode(tile: TileUpdate) -> io::Result<Self> {
        let rgb = tile.image.into_rgb8();
        let mut bytes = Vec::new();
        BmpEncoder::new(&mut bytes)
            .encode(
                rgb.as_raw(),
                rgb.width(),
                rgb.height(),
                ExtendedColorType::Rgb8,
            )
            .map_err(io::Error::other)?;
        Ok(Self {
            device_index: tile.device_index,
            is_strip: tile.device_index >= 15,
            bmp_base64: STANDARD.encode(bytes),
        })
    }

    pub(super) fn decode(self, profile: Profile) -> io::Result<TileUpdate> {
        let idx = self.device_index;
        if idx >= 18
            || self.is_strip != (idx >= 15)
            || (profile == Profile::Plus && (10..15).contains(&idx))
        {
            return Err(io::Error::other("Invalid hardware tile index"));
        }
        let format = super::tile_format(idx);
        let bytes = STANDARD.decode(self.bmp_base64).map_err(io::Error::other)?;
        let dimensions = ImageReader::with_format(std::io::Cursor::new(&bytes), ImageFormat::Bmp)
            .into_dimensions()
            .map_err(io::Error::other)?;
        if dimensions != (format.size.0 as u32, format.size.1 as u32) {
            return Err(io::Error::other("Invalid BMP tile dimensions"));
        }
        let image: DynamicImage = image::load_from_memory_with_format(&bytes, ImageFormat::Bmp)
            .map_err(io::Error::other)?;
        Ok(TileUpdate {
            device_index: idx,
            format,
            image,
        })
    }
}

// Keep partial lines across cancellation when a local command wins the session event loop.
pub(super) struct Lines<R> {
    reader: BufReader<R>,
    pending: Vec<u8>,
}

impl<R: AsyncRead + Unpin> Lines<R> {
    pub(super) fn new(reader: R) -> Self {
        Self {
            reader: BufReader::new(reader),
            pending: Vec::new(),
        }
    }

    pub(super) async fn read<T: DeserializeOwned>(&mut self) -> io::Result<T> {
        loop {
            let buf = self.reader.fill_buf().await?;
            if buf.is_empty() {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            let newline = buf.iter().position(|b| *b == b'\n');
            let n = newline.unwrap_or(buf.len());
            if self.pending.len() + n > MAX_HUB_LINE_BYTES {
                return Err(io::Error::other("Hub message too large"));
            }
            self.pending.extend_from_slice(&buf[..n]);
            self.reader.consume(n + usize::from(newline.is_some()));
            if newline.is_some() {
                let msg = serde_json::from_slice(&self.pending).map_err(io::Error::other);
                self.pending.clear();
                return msg;
            }
        }
    }
}

pub(super) async fn send<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    msg: &T,
) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(msg).map_err(io::Error::other)?;
    if bytes.len() > MAX_HUB_LINE_BYTES {
        return Err(io::Error::other("Hub message too large"));
    }
    bytes.push(b'\n');
    tokio::time::timeout(Duration::from_secs(1), writer.write_all(&bytes)).await?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_line_survives_cancellation_and_oversize_is_rejected() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let (mut writer, reader) = tokio::io::duplex(128);
                let mut lines = Lines::new(reader);
                writer.write_all(b"\"Master").await.unwrap();
                assert!(
                    tokio::time::timeout(Duration::from_millis(5), lines.read::<Reply>())
                        .await
                        .is_err()
                );
                writer.write_all(b"Closing\"\n").await.unwrap();
                assert!(matches!(lines.read().await.unwrap(), Reply::MasterClosing));

                let oversized = vec![b'x'; MAX_HUB_LINE_BYTES + 1];
                assert!(Lines::new(oversized.as_slice())
                    .read::<Reply>()
                    .await
                    .is_err());
            });
    }
}
