use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, SystemTime},
};

use image::DynamicImage;
use mirajazz::types::ImageFormat as MirajazzImageFormat;
use mirajazz::{
    device::{list_devices, Device},
    error::MirajazzError,
    state::DeviceStateUpdate,
    types::HidDeviceInfo,
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::{runtime::Runtime, sync::mpsc, task::JoinHandle};

use crate::{
    frame::TileCache,
    hub::{
        default_hub_config, open_cached, HardwareOpener, HubControl, HubFuture, HubHardware,
        OpenedHardware, SharedHubSession,
    },
    input::process_raw_input,
    model::{
        self, device_descriptor_for, is_supported_vid_pid, Profile, IMAGE_MODE,
        PHYSICAL_ENCODER_COUNT, PHYSICAL_KEY_COUNT, PROTOCOL_VERSION, QUERIES,
    },
    AdapterError, Result,
};

const KEEPALIVE_PERIOD: Duration = Duration::from_secs(2);
const RESUME_GAP: Duration = Duration::from_secs(30);

#[derive(Debug)]
pub enum BackendEvent {
    Update(DeviceStateUpdate),
    Disconnected(String),
}

pub trait Backend {
    fn firmware(&self) -> &str;
    fn simulated(&self) -> bool {
        false
    }
    fn discover(&mut self, profile: Profile) -> Result<Vec<Value>>;
    fn open(&mut self, device_id: &str, brightness: u8, profile: Profile) -> Result<()>;
    fn frame(&mut self, jpeg: &[u8], profile: Profile) -> Result<()>;
    fn control(&mut self, name: &str, value: Option<u8>) -> Result<()>;
    fn adjust_brightness(&mut self, delta: i8) -> Result<()> {
        let _ = delta;
        Ok(())
    }
    fn poll(&mut self) -> Result<Vec<DeviceStateUpdate>>;
    fn close(&mut self) -> Result<()>;
}

fn stable_device_id(dev: &HidDeviceInfo, occurrence: usize) -> String {
    let mut hasher = Sha256::new();
    hasher.update(format!("{:04x}:{:04x}:", dev.vendor_id, dev.product_id));
    if let Some(serial) = &dev.serial_number {
        hasher.update(serial.as_bytes());
    } else {
        hasher.update(format!("no-serial-{occurrence}").as_bytes());
    }
    let digest = hasher.finalize();
    let hex: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
    format!("mirabox-n1-{hex}")
}

struct RealMirajazzHardware {
    device: Arc<Device>,
    firmware: String,
    tasks: std::sync::Mutex<Vec<JoinHandle<()>>>,
}

impl RealMirajazzHardware {
    async fn open(info: HidDeviceInfo, brightness: u8) -> Result<OpenedHardware> {
        let firmware = Device::read_firmware_version(&info)
            .await
            .ok()
            .flatten()
            .unwrap_or_else(|| "unknown".to_string());
        let device = Device::connect(
            &info,
            PROTOCOL_VERSION,
            PHYSICAL_KEY_COUNT,
            PHYSICAL_ENCODER_COUNT,
        )
        .await
        .map_err(|e| MirajazzBackend::map_err("ERR_DEVICE_OPEN", e))?;
        let init = async {
            device.set_brightness(brightness).await?;
            device.set_mode(IMAGE_MODE).await?;
            device.clear_all_button_images().await?;
            device.flush().await
        }
        .await;
        if let Err(error) = init {
            let _ = device.shutdown().await;
            return Err(MirajazzBackend::map_err("ERR_DEVICE_OPEN", error));
        }
        let device = Arc::new(device);
        let (tx, rx) = mpsc::unbounded_channel();
        let reader_device = Arc::clone(&device);
        let reader_tx = tx.clone();
        let reader_task = tokio::spawn(async move {
            let reader = reader_device.get_reader(process_raw_input);
            loop {
                match reader.read(None).await {
                    Ok(updates) => {
                        for update in updates {
                            if reader_tx.send(BackendEvent::Update(update)).is_err() {
                                return;
                            }
                        }
                    }
                    Err(MirajazzError::ImageError(_)) | Err(MirajazzError::BadData) => continue,
                    Err(error) => {
                        let _ = reader_tx.send(BackendEvent::Disconnected(error.to_string()));
                        return;
                    }
                }
            }
        });

        let keepalive_device = Arc::clone(&device);
        let keepalive_tx = tx;
        let keepalive_task = tokio::spawn(async move {
            let mut last_tick = SystemTime::now();
            loop {
                tokio::time::sleep(KEEPALIVE_PERIOD).await;
                let now = SystemTime::now();
                let elapsed = now.duration_since(last_tick).unwrap_or(Duration::ZERO);
                last_tick = now;
                if elapsed >= RESUME_GAP {
                    let _ = keepalive_tx.send(BackendEvent::Disconnected(
                        "Host resumed from suspend; reconnecting Mirabox N1".into(),
                    ));
                    return;
                }
                if let Err(error) = keepalive_device.keep_alive().await {
                    let _ = keepalive_tx.send(BackendEvent::Disconnected(format!(
                        "Mirabox N1 keep-alive failed: {error}"
                    )));
                    return;
                }
            }
        });

        Ok((
            Arc::new(Self {
                device,
                firmware,
                tasks: std::sync::Mutex::new(vec![reader_task, keepalive_task]),
            }),
            rx,
        ))
    }
}

impl HubHardware for RealMirajazzHardware {
    fn firmware(&self) -> &str {
        &self.firmware
    }

    fn set_tile(
        &self,
        index: u8,
        format: MirajazzImageFormat,
        image: DynamicImage,
    ) -> HubFuture<'_, Result<()>> {
        Box::pin(async move {
            self.device
                .set_button_image(index, format, image)
                .await
                .map_err(|e| MirajazzBackend::map_err("ERR_USB_WRITE", e))
        })
    }

    fn flush(&self) -> HubFuture<'_, Result<()>> {
        Box::pin(async {
            self.device
                .flush()
                .await
                .map_err(|e| MirajazzBackend::map_err("ERR_USB_WRITE", e))
        })
    }

    fn set_brightness(&self, level: u8) -> HubFuture<'_, Result<()>> {
        Box::pin(async move {
            self.device
                .set_brightness(level)
                .await
                .map_err(|e| MirajazzBackend::map_err("ERR_CONTROL", e))
        })
    }

    fn keep_alive(&self) -> HubFuture<'_, Result<()>> {
        Box::pin(async {
            self.device
                .keep_alive()
                .await
                .map_err(|e| MirajazzBackend::map_err("ERR_USB_DISCONNECTED", e))
        })
    }

    fn shutdown(&self) -> HubFuture<'_, ()> {
        Box::pin(async {
            let tasks = std::mem::take(&mut *self.tasks.lock().unwrap_or_else(|e| e.into_inner()));
            for task in &tasks {
                task.abort();
            }
            for task in tasks {
                let _ = task.await;
            }
            let _ = self.device.shutdown().await;
        })
    }
}

pub struct MirajazzBackend {
    runtime: Runtime,
    discovered: HashMap<String, HidDeviceInfo>,
    session: Option<SharedHubSession>,
    last_tiles: Option<(String, Profile, Arc<std::sync::Mutex<TileCache>>)>,
}

impl MirajazzBackend {
    pub fn new() -> Result<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .map_err(|error| AdapterError::new("ERR_RUNTIME", error.to_string()))?;
        Ok(Self {
            runtime,
            discovered: HashMap::new(),
            session: None,
            last_tiles: None,
        })
    }

    fn session(&self) -> Result<&SharedHubSession> {
        self.session
            .as_ref()
            .ok_or_else(|| AdapterError::new("ERR_DEVICE_CLOSED", "Device is not open"))
    }

    fn map_err(code: &str, error: MirajazzError) -> AdapterError {
        AdapterError::new(code, error.to_string())
    }
}

impl Backend for MirajazzBackend {
    fn firmware(&self) -> &str {
        self.session
            .as_ref()
            .map_or("unknown", |session| session.firmware.as_str())
    }

    fn discover(&mut self, profile: Profile) -> Result<Vec<Value>> {
        let devices = self
            .runtime
            .block_on(list_devices(&QUERIES))
            .map_err(|error| Self::map_err("ERR_DISCOVERY", error))?;

        let mut found = Vec::new();
        let mut next_map = HashMap::new();
        for (index, dev) in devices.into_iter().enumerate() {
            let info: HidDeviceInfo = (*dev).clone();
            if !is_supported_vid_pid(info.vendor_id, info.product_id) {
                continue;
            }
            let id = stable_device_id(&info, index);
            if next_map.contains_key(&id) {
                continue;
            }
            next_map.insert(id.clone(), info);
            found.push(device_descriptor_for(profile, &id, "", false));
        }
        self.discovered = next_map;
        Ok(found)
    }

    fn open(&mut self, device_id: &str, brightness: u8, profile: Profile) -> Result<()> {
        if self.session.is_some() {
            return Err(AdapterError::new(
                "ERR_STATE",
                "Close the current Mirabox N1 session before opening another",
            ));
        }
        if !self.discovered.contains_key(device_id) {
            self.discover(profile)?;
        }
        let info = self.discovered.get(device_id).cloned().ok_or_else(|| {
            AdapterError::new("ERR_DEVICE_NOT_FOUND", "Mirabox N1 device not found")
        })?;
        let opener: HardwareOpener =
            Arc::new(move |level| Box::pin(RealMirajazzHardware::open(info.clone(), level)));
        let cache = self
            .last_tiles
            .as_ref()
            .filter(|(id, p, _)| id == device_id && *p == profile)
            .map(|(_, _, tiles)| tiles.clone())
            .unwrap_or_default();
        self.session = Some(self.runtime.block_on(open_cached(
            default_hub_config(device_id),
            device_id.to_owned(),
            profile,
            brightness,
            opener,
            Arc::clone(&cache),
        ))?);
        self.last_tiles = Some((device_id.to_owned(), profile, cache));
        Ok(())
    }

    fn frame(&mut self, jpeg: &[u8], _profile: Profile) -> Result<()> {
        self.runtime.block_on(self.session()?.frame(jpeg))
    }

    fn control(&mut self, name: &str, value: Option<u8>) -> Result<()> {
        let command = match name {
            "brightness" => HubControl::Brightness(value.unwrap_or(52).min(100)),
            "sleep" => HubControl::Sleep,
            "wake" => HubControl::Wake,
            _ => {
                return Err(AdapterError::new(
                    "ERR_UNSUPPORTED",
                    "Unsupported volatile control for Mirabox N1",
                ))
            }
        };
        self.runtime.block_on(self.session()?.control(command))
    }

    fn adjust_brightness(&mut self, delta: i8) -> Result<()> {
        self.runtime
            .block_on(self.session()?.control(HubControl::AdjustBrightness(delta)))
    }

    fn poll(&mut self) -> Result<Vec<DeviceStateUpdate>> {
        self.session
            .as_mut()
            .map_or_else(|| Ok(Vec::new()), SharedHubSession::poll)
    }

    fn close(&mut self) -> Result<()> {
        if let Some(session) = self.session.take() {
            self.runtime.block_on(session.close())?;
        }
        Ok(())
    }
}

#[derive(Default)]
pub struct FakeBackend {
    opened: bool,
    firmware: Option<String>,
    brightness: u8,
    sleeping: bool,
    tile_cache: TileCache,
    queued_updates: Vec<DeviceStateUpdate>,
}

impl FakeBackend {
    pub fn with_firmware(firmware: impl Into<String>) -> Self {
        Self {
            firmware: Some(firmware.into()),
            ..Self::default()
        }
    }

    pub fn push_update(&mut self, update: DeviceStateUpdate) {
        self.queued_updates.push(update);
    }

    pub fn current_brightness(&self) -> u8 {
        self.brightness
    }
}

impl Backend for FakeBackend {
    fn firmware(&self) -> &str {
        self.firmware.as_deref().unwrap_or("V1.N1.SIM")
    }

    fn simulated(&self) -> bool {
        true
    }

    fn discover(&mut self, profile: Profile) -> Result<Vec<Value>> {
        Ok(vec![device_descriptor_for(
            profile,
            profile.fake_device_id(),
            self.firmware(),
            true,
        )])
    }

    fn open(&mut self, device_id: &str, brightness: u8, profile: Profile) -> Result<()> {
        if device_id != profile.fake_device_id() || self.opened {
            return Err(AdapterError::new(
                "ERR_DEVICE_OPEN",
                "Invalid fake device or open state",
            ));
        }
        self.opened = true;
        self.brightness = brightness;
        self.sleeping = false;
        self.tile_cache.clear();
        Ok(())
    }

    fn frame(&mut self, jpeg: &[u8], profile: Profile) -> Result<()> {
        let _ = self.tile_cache.extract_changed(jpeg, profile)?;
        Ok(())
    }

    fn control(&mut self, name: &str, value: Option<u8>) -> Result<()> {
        match name {
            "brightness" => {
                self.brightness = value.unwrap_or(52).min(100);
                Ok(())
            }
            "sleep" => {
                self.sleeping = true;
                Ok(())
            }
            "wake" => {
                self.sleeping = false;
                self.tile_cache.clear();
                Ok(())
            }
            _ => Err(AdapterError::new(
                "ERR_UNSUPPORTED",
                "Unsupported volatile control for Mirabox N1",
            )),
        }
    }

    fn adjust_brightness(&mut self, delta: i8) -> Result<()> {
        self.brightness = (self.brightness as i16 + i16::from(delta)).clamp(5, 100) as u8;
        self.sleeping = false;
        Ok(())
    }

    fn poll(&mut self) -> Result<Vec<DeviceStateUpdate>> {
        Ok(std::mem::take(&mut self.queued_updates))
    }

    fn close(&mut self) -> Result<()> {
        self.opened = false;
        self.tile_cache.clear();
        Ok(())
    }
}

pub fn expected_firmware_hint() -> &'static str {
    let _ = model::current();
    "unverified"
}
