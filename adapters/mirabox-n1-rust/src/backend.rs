use std::{
    collections::HashMap,
    sync::{mpsc, Arc},
    time::{Duration, SystemTime},
};

use mirajazz::{
    device::{list_devices, Device},
    error::MirajazzError,
    state::DeviceStateUpdate,
    types::HidDeviceInfo,
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::{runtime::Runtime, task::JoinHandle};

use crate::{
    frame::TileCache,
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

struct ActiveSession {
    device: Arc<Device>,
    events_rx: mpsc::Receiver<BackendEvent>,
    reader_task: JoinHandle<()>,
    keepalive_task: JoinHandle<()>,
    brightness: u8,
    sleeping: bool,
    tile_cache: TileCache,
}

pub struct MirajazzBackend {
    runtime: Runtime,
    discovered: HashMap<String, HidDeviceInfo>,
    session: Option<ActiveSession>,
    firmware: String,
}

impl MirajazzBackend {
    pub fn new() -> Result<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_time()
            .build()
            .map_err(|error| AdapterError::new("ERR_RUNTIME", error.to_string()))?;
        Ok(Self {
            runtime,
            discovered: HashMap::new(),
            session: None,
            firmware: String::new(),
        })
    }

    fn map_err(code: &str, error: MirajazzError) -> AdapterError {
        AdapterError::new(code, error.to_string())
    }
}

impl Backend for MirajazzBackend {
    fn firmware(&self) -> &str {
        if self.firmware.is_empty() {
            "unknown"
        } else {
            &self.firmware
        }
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

    fn open(&mut self, device_id: &str, brightness: u8, _profile: Profile) -> Result<()> {
        if self.session.is_some() {
            return Err(AdapterError::new(
                "ERR_STATE",
                "Close the current Mirabox N1 session before opening another",
            ));
        }
        let info = match self.discovered.get(device_id).cloned() {
            Some(info) => info,
            None => {
                // Re-scan once in case open is called directly after reconnect.
                let devices = self
                    .runtime
                    .block_on(list_devices(&QUERIES))
                    .map_err(|error| Self::map_err("ERR_DISCOVERY", error))?;
                let mut matched = None;
                for (index, dev) in devices.into_iter().enumerate() {
                    let dev_info: HidDeviceInfo = (*dev).clone();
                    if !is_supported_vid_pid(dev_info.vendor_id, dev_info.product_id) {
                        continue;
                    }
                    let id = stable_device_id(&dev_info, index);
                    self.discovered.insert(id.clone(), dev_info.clone());
                    if id == device_id {
                        matched = Some(dev_info);
                    }
                }
                matched.ok_or_else(|| {
                    AdapterError::new("ERR_DEVICE_NOT_FOUND", "Mirabox N1 device not found")
                })?
            }
        };

        let (device, firmware) = self.runtime.block_on(async {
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
            .map_err(|error| Self::map_err("ERR_DEVICE_OPEN", error))?;

            // Initialize via set_brightness first, then switch N1 out of numpad layer into PC mode.
            device
                .set_brightness(brightness)
                .await
                .map_err(|error| Self::map_err("ERR_DEVICE_OPEN", error))?;
            device
                .set_mode(IMAGE_MODE)
                .await
                .map_err(|error| Self::map_err("ERR_DEVICE_OPEN", error))?;
            device
                .clear_all_button_images()
                .await
                .map_err(|error| Self::map_err("ERR_DEVICE_OPEN", error))?;
            device
                .flush()
                .await
                .map_err(|error| Self::map_err("ERR_DEVICE_OPEN", error))?;

            Ok::<_, AdapterError>((Arc::new(device), firmware))
        })?;

        let (tx, rx) = mpsc::channel::<BackendEvent>();

        let reader_device = Arc::clone(&device);
        let reader_tx = tx.clone();
        let reader_task = self.runtime.spawn(async move {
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
        let keepalive_task = self.runtime.spawn(async move {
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

        self.firmware = firmware;
        self.session = Some(ActiveSession {
            device,
            events_rx: rx,
            reader_task,
            keepalive_task,
            brightness,
            sleeping: false,
            tile_cache: TileCache::default(),
        });
        Ok(())
    }

    fn frame(&mut self, jpeg: &[u8], profile: Profile) -> Result<()> {
        let session = self
            .session
            .as_mut()
            .ok_or_else(|| AdapterError::new("ERR_DEVICE_CLOSED", "Device is not open"))?;
        let updates = session.tile_cache.extract_changed(jpeg, profile)?;
        if updates.is_empty() {
            return Ok(());
        }
        let device = Arc::clone(&session.device);
        self.runtime.block_on(async move {
            for tile in updates {
                device
                    .set_button_image(tile.device_index, tile.format, tile.image)
                    .await
                    .map_err(|error| Self::map_err("ERR_USB_WRITE", error))?;
            }
            device
                .flush()
                .await
                .map_err(|error| Self::map_err("ERR_USB_WRITE", error))?;
            Ok::<_, AdapterError>(())
        })
    }

    fn control(&mut self, name: &str, value: Option<u8>) -> Result<()> {
        let session = self
            .session
            .as_mut()
            .ok_or_else(|| AdapterError::new("ERR_DEVICE_CLOSED", "Device is not open"))?;
        let device = Arc::clone(&session.device);
        match name {
            "brightness" => {
                let level = value.unwrap_or(52).min(100);
                session.brightness = level;
                if !session.sleeping {
                    self.runtime
                        .block_on(device.set_brightness(level))
                        .map_err(|error| Self::map_err("ERR_CONTROL", error))?;
                }
                Ok(())
            }
            "sleep" => {
                session.sleeping = true;
                self.runtime
                    .block_on(device.set_brightness(0))
                    .map_err(|error| Self::map_err("ERR_CONTROL", error))?;
                Ok(())
            }
            "wake" => {
                session.sleeping = false;
                session.tile_cache.clear();
                let level = session.brightness;
                self.runtime
                    .block_on(device.set_brightness(level))
                    .map_err(|error| Self::map_err("ERR_CONTROL", error))?;
                Ok(())
            }
            _ => Err(AdapterError::new(
                "ERR_UNSUPPORTED",
                "Unsupported volatile control for Mirabox N1",
            )),
        }
    }

    fn adjust_brightness(&mut self, delta: i8) -> Result<()> {
        let session = match self.session.as_mut() {
            Some(session) => session,
            None => return Ok(()),
        };
        let next = (session.brightness as i16 + i16::from(delta)).clamp(5, 100) as u8;
        if next == session.brightness && !session.sleeping {
            return Ok(());
        }
        session.brightness = next;
        session.sleeping = false;
        let device = Arc::clone(&session.device);
        self.runtime
            .block_on(device.set_brightness(next))
            .map_err(|error| Self::map_err("ERR_CONTROL", error))?;
        Ok(())
    }

    fn poll(&mut self) -> Result<Vec<DeviceStateUpdate>> {
        let Some(session) = self.session.as_ref() else {
            return Ok(Vec::new());
        };
        let mut updates = Vec::new();
        while let Ok(event) = session.events_rx.try_recv() {
            match event {
                BackendEvent::Update(update) => updates.push(update),
                BackendEvent::Disconnected(reason) => {
                    return Err(AdapterError::new("ERR_USB_DISCONNECTED", reason));
                }
            }
        }
        Ok(updates)
    }

    fn close(&mut self) -> Result<()> {
        if let Some(session) = self.session.take() {
            session.reader_task.abort();
            session.keepalive_task.abort();
            let device = session.device;
            let _ = self.runtime.block_on(device.shutdown());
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
