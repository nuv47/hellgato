//! One elected USB owner per physical N1. Each worker retains its own frame for promotion.
mod master;
mod wire;

use std::{
    collections::HashSet,
    fs::{self, OpenOptions},
    future::Future,
    io::{self, ErrorKind, Write},
    path::Path,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

use futures_lite::future;
use image::DynamicImage;
use mirajazz::{state::DeviceStateUpdate, types::ImageFormat as MirajazzImageFormat};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::{
    net::{
        tcp::{OwnedReadHalf, OwnedWriteHalf},
        TcpListener, TcpStream,
    },
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::{sleep, timeout},
};

use crate::{
    backend::BackendEvent,
    frame::{TileCache, TileUpdate},
    model::{key_image_format, strip_image_format, Profile},
    AdapterError, Result,
};
use master::{Activity, Listener, Master};
use wire::{proof, send, Lines, Reply, Request, WireTile, MAGIC};

pub type HubFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub trait HubHardware: Send + Sync + 'static {
    fn firmware(&self) -> &str;
    fn set_tile(
        &self,
        index: u8,
        format: MirajazzImageFormat,
        image: DynamicImage,
    ) -> HubFuture<'_, Result<()>>;
    fn flush(&self) -> HubFuture<'_, Result<()>>;
    fn set_brightness(&self, level: u8) -> HubFuture<'_, Result<()>>;
    fn keep_alive(&self) -> HubFuture<'_, Result<()>>;
    fn shutdown(&self) -> HubFuture<'_, ()>;
}

pub type OpenedHardware = (Arc<dyn HubHardware>, mpsc::UnboundedReceiver<BackendEvent>);
pub type HardwareOpener =
    Arc<dyn Fn(u8) -> HubFuture<'static, Result<OpenedHardware>> + Send + Sync>;

#[derive(Clone)]
pub struct HubConfig {
    pub ports: Vec<u16>,
    pub secret: String,
}

fn hub_error(e: impl std::fmt::Display) -> AdapterError {
    AdapterError::new("ERR_HUB", e.to_string())
}

fn random_bytes() -> io::Result<[u8; 32]> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).map_err(|e| io::Error::other(e.to_string()))?;
    Ok(bytes)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn load_key(path: &Path) -> io::Result<String> {
    let read = || {
        let key = fs::read_to_string(path)?;
        if key.len() == 64 && key.bytes().all(|c| c.is_ascii_hexdigit()) {
            Ok(key)
        } else {
            Err(io::Error::other("Invalid Mirabox hub key file"))
        }
    };
    match read() {
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        result => return result,
    }
    fs::create_dir_all(
        path.parent()
            .ok_or_else(|| io::Error::other("Invalid hub key path"))?,
    )?;
    let tmp = path.with_extension(format!("{}.tmp", hex(&random_bytes()?[..12])));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp)?;
    // Publish only complete keys, without replacing another worker's winner.
    let result = (|| {
        file.write_all(hex(&random_bytes()?).as_bytes())?;
        file.sync_all()?;
        drop(file);
        match fs::hard_link(&tmp, path) {
            Ok(()) => read(),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => read(),
            Err(e) => Err(e),
        }
    })();
    let _ = fs::remove_file(tmp);
    result
}

fn candidate_ports(device_id: &str) -> Vec<u16> {
    let digest = Sha256::digest(format!("hellgato-mirabox-n1-hub-v1:{device_id}"));
    let mut ports = Vec::with_capacity(8);
    for word in digest.chunks_exact(4) {
        let mut offset =
            (u32::from_be_bytes(word.try_into().expect("four-byte chunk")) % 8000) as u16;
        while ports.contains(&(54000 + offset)) {
            offset = (offset + 1) % 8000;
        }
        ports.push(54000 + offset);
    }
    ports
}

pub fn default_hub_config(device_id: &str) -> HubConfig {
    let path = std::env::var_os("LOCALAPPDATA")
        .filter(|dir| !dir.is_empty())
        .map(std::path::PathBuf::from)
        .map(|dir| dir.join("Hellgato").join("mirabox-n1-hub.key"))
        .unwrap_or_else(|| std::env::temp_dir().join("hellgato-mirabox-n1-hub.key"));
    HubConfig {
        ports: candidate_ports(device_id),
        // An unavailable key disables election. Never substitute a per-process credential.
        secret: load_key(&path).unwrap_or_default(),
    }
}

fn tile_format(idx: u8) -> MirajazzImageFormat {
    if idx < 15 {
        key_image_format()
    } else {
        strip_image_format()
    }
}

pub fn tile_owner(idx: u8, peers: &HashSet<Profile>) -> Option<Profile> {
    use Profile::*;
    match idx {
        0..=17 if peers.contains(&Xl) => Some(Xl),
        0..=14 if peers.contains(&Mk2) => Some(Mk2),
        0..=9 | 15..=17 if peers.contains(&Plus) => Some(Plus),
        15..=17 if peers.contains(&Mk2) => Some(Mk2),
        _ => None,
    }
}

pub fn route_update(update: &DeviceStateUpdate, peers: &HashSet<Profile>) -> Option<Profile> {
    use DeviceStateUpdate::*;
    match *update {
        ButtonDown(k) | ButtonUp(k) if k < 15 => tile_owner(k, peers),
        EncoderDown(e) | EncoderUp(e) if e < 3 => [Profile::Xl, Profile::Plus]
            .into_iter()
            .find(|p| peers.contains(p)),
        EncoderTwist(2, _) => [Profile::Xl, Profile::Plus, Profile::Mk2]
            .into_iter()
            .find(|p| peers.contains(p)),
        _ => None,
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub enum HubControl {
    Brightness(u8),
    Sleep,
    Wake,
    AdjustBrightness(i8),
}

enum Output {
    Tiles(Vec<TileUpdate>),
    Control(HubControl),
}

struct Election {
    config: HubConfig,
    device_id: String,
    profile: Profile,
    open_hw: HardwareOpener,
}

struct Client {
    lines: Lines<OwnedReadHalf>,
    writer: OwnedWriteHalf,
}

enum Link {
    Master(Master),
    Client(Client),
}

impl Election {
    async fn elect(&self, brightness: u8) -> Result<(Link, String)> {
        let mut available = None;
        let mut authenticated_timeout = false;
        for &port in &self.config.ports {
            let address = (std::net::Ipv4Addr::LOCALHOST, port);
            for attempt in 0..2 {
                match TcpListener::bind(address).await {
                    Ok(listener) => {
                        // A previously occupied earlier port may have become free while a hub
                        // was serving a later candidate. Check every occupied port before USB open.
                        if available.is_none() {
                            available = Some(Listener::start(
                                listener,
                                self.config.clone(),
                                self.device_id.clone(),
                            ));
                        }
                        break;
                    }
                    Err(e) if e.kind() == ErrorKind::AddrInUse => {}
                    Err(_) => break,
                }
                let stream =
                    match timeout(Duration::from_millis(500), TcpStream::connect(address)).await {
                        Ok(Ok(stream)) => stream,
                        Ok(Err(e)) if attempt == 0 && e.kind() == ErrorKind::ConnectionRefused => {
                            continue
                        }
                        _ => break,
                    };
                let (reader, mut writer) = stream.into_split();
                let mut lines = Lines::new(reader);
                let nonce = random_bytes().map_err(hub_error)?;
                let identify = async {
                    send(
                        &mut writer,
                        &Request::Probe {
                            nonce,
                            device_id: self.device_id.clone(),
                        },
                    )
                    .await?;
                    lines.read::<Reply>().await
                };
                match timeout(Duration::from_secs(1), identify).await {
                    Ok(Ok(Reply::Proof { proof: answer })) => {
                        if answer != proof(&self.config.secret, &self.device_id, &nonce) {
                            return Err(AdapterError::new(
                                "ERR_HUB_AUTH",
                                "Mirabox hub credentials differ",
                            ));
                        }
                    }
                    _ => break,
                }
                let hello = Request::Hello {
                    magic: MAGIC.into(),
                    secret: self.config.secret.clone(),
                    device_id: self.device_id.clone(),
                    profile: self.profile,
                    brightness,
                };
                let join = async {
                    send(&mut writer, &hello).await?;
                    lines.read::<Reply>().await
                };
                match timeout(Duration::from_secs(1), join).await {
                    Ok(Ok(Reply::Welcome { firmware })) => {
                        return Ok((Link::Client(Client { lines, writer }), firmware))
                    }
                    Ok(Ok(Reply::Rejected { code, message })) => {
                        return Err(AdapterError::new(&code, message))
                    }
                    _ => {
                        authenticated_timeout = true;
                        break;
                    }
                }
            }
        }
        if authenticated_timeout {
            return Err(hub_error(
                "Authenticated Mirabox hub did not complete admission",
            ));
        }
        let listener = available.ok_or_else(|| hub_error("No available Mirabox hub port"))?;
        let (master, firmware) =
            Master::open(listener, self.profile, brightness, &self.open_hw).await?;
        Ok((Link::Master(master), firmware))
    }
}

enum Command {
    Frame(Vec<u8>),
    Control(HubControl),
}
type Call = (Command, oneshot::Sender<Result<()>>);

enum SessionEnd {
    Closed,
    Recover(Option<oneshot::Sender<Result<()>>>),
}

enum Event {
    Call(Option<Call>),
    Master(Activity),
    Client(io::Result<Reply>),
}

impl Link {
    async fn next(&mut self) -> Event {
        match self {
            Self::Master(master) => Event::Master(master.next().await),
            Self::Client(client) => Event::Client(client.lines.read().await),
        }
    }

    async fn apply(&mut self, profile: Profile, output: Output) -> Result<()> {
        match self {
            Self::Master(master) => master.apply(profile, output).await,
            Self::Client(client) => {
                let request = match output {
                    Output::Tiles(tiles) => Request::SubmitTiles {
                        tiles: tiles
                            .into_iter()
                            .map(WireTile::encode)
                            .collect::<io::Result<_>>()
                            .map_err(hub_error)?,
                    },
                    Output::Control(command) => Request::Control { command },
                };
                send(&mut client.writer, &request).await.map_err(hub_error)
            }
        }
    }

    async fn close(self, reason: Option<String>) {
        match self {
            Self::Master(master) => master.shutdown(reason).await,
            Self::Client(mut client) => {
                if send(&mut client.writer, &Request::Goodbye).await.is_ok() {
                    // Wait for the master to remove this profile before a caller reopens it.
                    let _ = timeout(Duration::from_secs(1), async {
                        while client.lines.read::<Reply>().await.is_ok() {}
                    })
                    .await;
                }
            }
        }
    }
}

struct Worker {
    election: Election,
    cache: Arc<std::sync::Mutex<TileCache>>,
    brightness: u8,
    sleeping: bool,
    closing: Arc<AtomicBool>,
    events: mpsc::UnboundedSender<BackendEvent>,
}

impl Worker {
    fn prepare(&mut self, command: Command) -> Result<Option<Output>> {
        match command {
            Command::Frame(jpeg) => {
                let tiles = self
                    .cache
                    .lock()
                    .map_err(hub_error)?
                    .extract_changed(&jpeg, self.election.profile)?;
                Ok((!tiles.is_empty()).then_some(Output::Tiles(tiles)))
            }
            Command::Control(control) => {
                match control {
                    HubControl::Brightness(level) => self.brightness = level.min(100),
                    HubControl::Sleep => self.sleeping = true,
                    HubControl::Wake => self.sleeping = false,
                    HubControl::AdjustBrightness(_) => {}
                }
                Ok(Some(Output::Control(control)))
            }
        }
    }

    async fn restore(&self, link: &mut Link) -> Result<()> {
        let profile = self.election.profile;
        let tiles = self.cache.lock().map_err(hub_error)?.snapshot_tiles();
        if let Link::Master(master) = link {
            return master.restore(profile, tiles, self.sleeping).await;
        }
        if self.sleeping {
            link.apply(profile, Output::Control(HubControl::Sleep))
                .await?;
        }
        link.apply(
            profile,
            Output::Control(HubControl::Brightness(self.brightness)),
        )
        .await?;
        link.apply(profile, Output::Tiles(tiles)).await
    }

    async fn recover(&self) -> Result<Link> {
        let mut last = hub_error("Hub closed");
        for _ in 0..5 {
            sleep(Duration::from_millis(200)).await;
            if self.closing.load(Ordering::Acquire) {
                break;
            }
            match self.election.elect(self.brightness).await {
                Ok((mut link, _)) => {
                    let restore = self.restore(&mut link).await;
                    match restore {
                        Ok(()) => return Ok(link),
                        Err(error) => {
                            link.close(Some(error.to_string())).await;
                            last = error;
                        }
                    }
                }
                Err(error) => last = error,
            }
        }
        Err(last)
    }

    async fn serve(
        &mut self,
        link: &mut Link,
        calls: &mut mpsc::Receiver<Call>,
    ) -> Result<SessionEnd> {
        loop {
            match future::race(link.next(), async { Event::Call(calls.recv().await) }).await {
                Event::Call(None) => return Ok(SessionEnd::Closed),
                Event::Call(Some((command, reply))) => {
                    match self.prepare(command) {
                        Ok(Some(output)) => {
                            if let Err(error) = link.apply(self.election.profile, output).await {
                                if matches!(link, Link::Client(_)) {
                                    // The cache already contains this frame or control. Complete the
                                    // in-flight request only after replay through the new owner.
                                    return Ok(SessionEnd::Recover(Some(reply)));
                                }
                                let _ = reply.send(Err(error.clone()));
                                return Err(error);
                            }
                            let _ = reply.send(Ok(()));
                        }
                        result => {
                            let _ = reply.send(result.map(|_| ()));
                        }
                    }
                }
                Event::Master(activity) => {
                    let Link::Master(master) = link else {
                        unreachable!()
                    };
                    if let Some(event) = master.process(activity).await? {
                        let _ = self.events.send(event);
                    }
                }
                Event::Client(Ok(Reply::Input { update })) => {
                    let _ = self.events.send(BackendEvent::Update(update.into()));
                }
                Event::Client(Ok(Reply::HardwareDisconnected { reason })) => {
                    return Err(hub_error(reason))
                }
                Event::Client(_) => return Ok(SessionEnd::Recover(None)),
            }
        }
    }

    async fn run(mut self, mut link: Link, mut calls: mpsc::Receiver<Call>) {
        loop {
            match self.serve(&mut link, &mut calls).await {
                Ok(SessionEnd::Closed) => {
                    link.close(None).await;
                    return;
                }
                Err(error) => {
                    let reason = error.to_string();
                    link.close(Some(reason.clone())).await;
                    self.disconnected(reason);
                    return;
                }
                Ok(SessionEnd::Recover(pending)) => {
                    drop(link);
                    if self.closing.load(Ordering::Acquire) {
                        return;
                    }
                    let result = self.recover().await;
                    if let Some(reply) = pending {
                        let _ = reply.send(result.as_ref().map(|_| ()).map_err(Clone::clone));
                    }
                    match result {
                        Ok(recovered) => link = recovered,
                        Err(error) => {
                            self.disconnected(error.to_string());
                            return;
                        }
                    }
                }
            }
        }
    }

    fn disconnected(&self, reason: String) {
        if !self.closing.load(Ordering::Acquire) {
            let _ = self.events.send(BackendEvent::Disconnected(reason));
        }
    }
}

pub struct SharedHubSession {
    pub firmware: String,
    calls: mpsc::Sender<Call>,
    events: mpsc::UnboundedReceiver<BackendEvent>,
    closing: Arc<AtomicBool>,
    task: JoinHandle<()>,
}

pub async fn connect_or_host(
    config: HubConfig,
    device_id: String,
    profile: Profile,
    brightness: u8,
    open_hw: HardwareOpener,
) -> Result<SharedHubSession> {
    open_cached(
        config,
        device_id,
        profile,
        brightness,
        open_hw,
        Arc::default(),
    )
    .await
}

pub(crate) async fn open_cached(
    config: HubConfig,
    device_id: String,
    profile: Profile,
    brightness: u8,
    open_hw: HardwareOpener,
    cache: Arc<std::sync::Mutex<TileCache>>,
) -> Result<SharedHubSession> {
    if config.secret.is_empty() {
        return Err(AdapterError::new(
            "ERR_HUB_AUTH",
            "Cannot load or create the Mirabox hub key",
        ));
    }
    let election = Election {
        config,
        device_id,
        profile,
        open_hw,
    };
    let (mut link, firmware) = election.elect(brightness).await?;
    let (calls, rx) = mpsc::channel(4);
    let (tx, events) = mpsc::unbounded_channel();
    let closing = Arc::new(AtomicBool::new(false));
    let worker = Worker {
        election,
        cache,
        brightness,
        sleeping: false,
        closing: closing.clone(),
        events: tx,
    };
    let tiles = worker.cache.lock().map_err(hub_error)?.snapshot_tiles();
    if !tiles.is_empty() {
        if let Err(error) = link.apply(profile, Output::Tiles(tiles)).await {
            link.close(Some(error.to_string())).await;
            return Err(error);
        }
    }
    let task = tokio::spawn(worker.run(link, rx));
    Ok(SharedHubSession {
        firmware,
        calls,
        events,
        closing,
        task,
    })
}

impl SharedHubSession {
    async fn call(&self, command: Command) -> Result<()> {
        let (reply, result) = oneshot::channel();
        self.calls
            .send((command, reply))
            .await
            .map_err(|_| hub_error("Hub session closed"))?;
        result.await.map_err(hub_error)?
    }

    pub async fn frame(&self, jpeg: &[u8]) -> Result<()> {
        self.call(Command::Frame(jpeg.to_vec())).await
    }

    pub async fn control(&self, command: HubControl) -> Result<()> {
        self.call(Command::Control(command)).await
    }

    pub fn poll(&mut self) -> Result<Vec<DeviceStateUpdate>> {
        let mut updates = Vec::new();
        while let Ok(event) = self.events.try_recv() {
            match event {
                BackendEvent::Update(update) => updates.push(update),
                BackendEvent::Disconnected(reason) => {
                    return Err(AdapterError::new("ERR_USB_DISCONNECTED", reason))
                }
            }
        }
        Ok(updates)
    }

    pub async fn close(self) -> Result<()> {
        self.closing.store(true, Ordering::Release);
        drop(self.calls);
        self.task.await.map_err(hub_error)
    }
}

#[cfg(test)]
mod tests;
