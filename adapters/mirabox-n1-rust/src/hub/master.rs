use std::{
    collections::{HashMap, HashSet},
    io,
    sync::Arc,
    time::Duration,
};

use futures_lite::future;
use image::{DynamicImage, RgbImage};
use tokio::{
    net::{tcp::OwnedWriteHalf, TcpListener, TcpStream},
    sync::{mpsc, oneshot},
    task::{JoinHandle, JoinSet},
    time::timeout,
};

use super::{
    route_update, tile_format, tile_owner,
    wire::{proof, send, Lines, Reply, Request, MAGIC},
    HubConfig, HubControl, HubHardware, Output,
};
use crate::{backend::BackendEvent, frame::TileUpdate, model::Profile, AdapterError, Result};

pub(super) enum Remote {
    Join {
        id: u64,
        profile: Profile,
        writer: OwnedWriteHalf,
        admitted: oneshot::Sender<bool>,
    },
    Output(u64, Profile, Output),
    Leave(u64, Profile),
}

async fn serve_socket(
    stream: TcpStream,
    id: u64,
    device_id: &str,
    config: &HubConfig,
    tx: mpsc::Sender<Remote>,
) -> io::Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut lines = Lines::new(reader);
    let handshake = async {
        let mut request = lines.read().await?;
        if let Request::Probe {
            nonce,
            device_id: requested,
        } = request
        {
            if requested != device_id {
                send(
                    &mut writer,
                    &Reply::Rejected {
                        code: "ERR_HUB_DEVICE".into(),
                        message: "Port belongs to another Mirabox device".into(),
                    },
                )
                .await?;
                return Err(io::Error::other("Different device"));
            }
            send(
                &mut writer,
                &Reply::Proof {
                    proof: proof(&config.secret, device_id, &nonce),
                },
            )
            .await?;
            request = lines.read().await?;
        }
        match request {
            Request::Hello {
                magic,
                secret,
                device_id: requested,
                profile,
                ..
            } if magic == MAGIC && requested == device_id && secret == config.secret => Ok(profile),
            _ => {
                send(
                    &mut writer,
                    &Reply::Rejected {
                        code: "ERR_HUB_AUTH".into(),
                        message: "Invalid hub handshake".into(),
                    },
                )
                .await?;
                Err(io::Error::other("Invalid hub handshake"))
            }
        }
    };
    let profile = timeout(Duration::from_secs(2), handshake).await??;
    let (admitted, accepted) = oneshot::channel();
    if tx
        .send(Remote::Join {
            id,
            profile,
            writer,
            admitted,
        })
        .await
        .is_err()
        || accepted.await != Ok(true)
    {
        return Ok(());
    }

    while let Ok(message) = lines.read().await {
        let output = match message {
            Request::SubmitTiles { tiles } if tiles.len() <= 18 => {
                let decoded: io::Result<Vec<_>> =
                    tiles.into_iter().map(|tile| tile.decode(profile)).collect();
                match decoded {
                    Ok(tiles) => Output::Tiles(tiles),
                    Err(_) => break,
                }
            }
            Request::Control { command } => Output::Control(command),
            _ => break,
        };
        if tx.send(Remote::Output(id, profile, output)).await.is_err() {
            return Ok(());
        }
    }
    let _ = tx.send(Remote::Leave(id, profile)).await;
    Ok(())
}

// Start answering probes as soon as a candidate port is reserved, including during USB init.
// A losing candidate drops this guard and its pending handshakes without touching hardware.
pub(super) struct Listener {
    task: JoinHandle<()>,
    incoming: mpsc::Receiver<Remote>,
}

impl Listener {
    pub(super) fn start(listener: TcpListener, config: HubConfig, device_id: String) -> Self {
        let (tx, remote) = mpsc::channel(8);
        let listener = tokio::spawn(async move {
            let mut sockets = JoinSet::new();
            let mut id = 0;
            while let Ok((stream, _)) = listener.accept().await {
                while sockets.try_join_next().is_some() {}
                if sockets.len() >= 16 {
                    continue;
                }
                id += 1;
                let (config, device_id, tx) = (config.clone(), device_id.clone(), tx.clone());
                sockets
                    .spawn(async move { serve_socket(stream, id, &device_id, &config, tx).await });
            }
        });
        Self {
            task: listener,
            incoming: remote,
        }
    }

    async fn stop(&mut self) {
        self.task.abort();
        let _ = (&mut self.task).await;
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub(super) struct Master {
    hw: Arc<dyn HubHardware>,
    hardware_events: mpsc::UnboundedReceiver<BackendEvent>,
    listener: Listener,
    writers: HashMap<Profile, (u64, OwnedWriteHalf)>,
    peers: HashSet<Profile>,
    sleeping: HashSet<Profile>,
    hardware_sleeping: bool,
    brightness: u8,
    tiles: HashMap<(Profile, u8), TileUpdate>,
}

pub(super) enum Activity {
    Remote(Remote),
    Hardware(BackendEvent),
}

impl Master {
    pub(super) async fn open(
        mut listener: Listener,
        profile: Profile,
        brightness: u8,
        open_hw: &super::HardwareOpener,
    ) -> Result<(Self, String)> {
        let (hw, hardware_events) = match open_hw(brightness).await {
            Ok(opened) => opened,
            Err(error) => {
                listener.stop().await;
                return Err(error);
            }
        };
        let firmware = hw.firmware().to_owned();
        Ok((
            Self {
                hw,
                hardware_events,
                listener,
                writers: HashMap::new(),
                peers: HashSet::from([profile]),
                sleeping: HashSet::new(),
                hardware_sleeping: false,
                brightness,
                tiles: HashMap::new(),
            },
            firmware,
        ))
    }

    pub(super) async fn next(&mut self) -> Activity {
        future::race(
            async { self.listener.incoming.recv().await.map(Activity::Remote) },
            async { self.hardware_events.recv().await.map(Activity::Hardware) },
        )
        .await
        .unwrap_or_else(|| {
            Activity::Hardware(BackendEvent::Disconnected(
                "Hub event channel closed".into(),
            ))
        })
    }

    pub(super) async fn process(&mut self, activity: Activity) -> Result<Option<BackendEvent>> {
        match activity {
            Activity::Hardware(BackendEvent::Disconnected(reason)) => {
                return Err(AdapterError::new("ERR_USB_DISCONNECTED", reason));
            }
            Activity::Hardware(BackendEvent::Update(update)) => {
                if let Some(owner) = route_update(&update, &self.peers) {
                    if let Some((_, writer)) = self.writers.get_mut(&owner) {
                        if send(
                            writer,
                            &Reply::Input {
                                update: update.into(),
                            },
                        )
                        .await
                        .is_err()
                        {
                            self.leave(owner).await?;
                        }
                    } else {
                        return Ok(Some(BackendEvent::Update(update)));
                    }
                }
            }
            Activity::Remote(Remote::Join {
                id,
                profile,
                mut writer,
                admitted,
            }) => {
                let conflict = if self.peers.contains(&profile) {
                    Some("Mirabox N1 is already open with this profile")
                } else if profile == Profile::Xl || self.peers.contains(&Profile::Xl) {
                    Some("Mirabox N1 is already open in an incompatible profile; disconnect the other profile first")
                } else {
                    None
                };
                if let Some(message) = conflict {
                    let _ = send(
                        &mut writer,
                        &Reply::Rejected {
                            code: "ERR_DEVICE_BUSY".into(),
                            message: message.into(),
                        },
                    )
                    .await;
                    return Ok(None);
                }
                if send(
                    &mut writer,
                    &Reply::Welcome {
                        firmware: self.hw.firmware().into(),
                    },
                )
                .await
                .is_ok()
                    && admitted.send(true).is_ok()
                {
                    let before = self.peers.clone();
                    self.peers.insert(profile);
                    self.writers.insert(profile, (id, writer));
                    self.reconcile(&before).await?;
                }
            }
            Activity::Remote(Remote::Leave(id, profile)) => {
                if self.current_peer(id, profile) {
                    self.leave(profile).await?;
                }
            }
            Activity::Remote(Remote::Output(id, profile, output)) => {
                if self.current_peer(id, profile) {
                    self.apply(profile, output).await?;
                }
            }
        }
        Ok(None)
    }

    fn current_peer(&self, id: u64, profile: Profile) -> bool {
        self.writers
            .get(&profile)
            .is_some_and(|(current, _)| *current == id)
    }

    async fn leave(&mut self, profile: Profile) -> Result<()> {
        let before = self.peers.clone();
        self.writers.remove(&profile);
        self.peers.remove(&profile);
        self.sleeping.remove(&profile);
        self.tiles.retain(|(p, _), _| *p != profile);
        self.reconcile(&before).await
    }

    async fn paint(&self, idx: u8) -> Result<()> {
        let format = tile_format(idx);
        let image = tile_owner(idx, &self.peers)
            .and_then(|owner| self.tiles.get(&(owner, idx)))
            .map(|tile| tile.image.clone())
            .unwrap_or_else(|| {
                DynamicImage::ImageRgb8(RgbImage::new(format.size.0 as u32, format.size.1 as u32))
            });
        self.hw.set_tile(idx, format, image).await
    }

    async fn reconcile(&mut self, before: &HashSet<Profile>) -> Result<()> {
        let sleeping = !self.peers.is_empty() && self.sleeping.len() == self.peers.len();
        let waking = self.hardware_sleeping && !sleeping;
        if sleeping != self.hardware_sleeping {
            self.hw
                .set_brightness(if sleeping { 0 } else { self.brightness })
                .await?;
            self.hardware_sleeping = sleeping;
        }
        if !sleeping {
            let mut dirty = false;
            for idx in 0..18 {
                if waking || tile_owner(idx, before) != tile_owner(idx, &self.peers) {
                    self.paint(idx).await?;
                    dirty = true;
                }
            }
            if dirty {
                self.hw.flush().await?;
            }
        }
        Ok(())
    }

    pub(super) async fn restore(
        &mut self,
        profile: Profile,
        tiles: Vec<TileUpdate>,
        sleeping: bool,
    ) -> Result<()> {
        for tile in tiles {
            self.tiles.insert((profile, tile.device_index), tile);
        }
        if sleeping {
            self.sleeping.insert(profile);
            self.hw.set_brightness(0).await?;
            self.hardware_sleeping = true;
        } else {
            // Paint even unowned LCDs: a former MK.2 master may have left keys 10–14 lit.
            for idx in 0..18 {
                self.paint(idx).await?;
            }
            self.hw.flush().await?;
        }
        Ok(())
    }

    pub(super) async fn apply(&mut self, profile: Profile, output: Output) -> Result<()> {
        match output {
            Output::Tiles(tiles) => {
                let mut dirty = false;
                for tile in tiles {
                    let idx = tile.device_index;
                    self.tiles.insert((profile, idx), tile);
                    if !self.hardware_sleeping && tile_owner(idx, &self.peers) == Some(profile) {
                        self.paint(idx).await?;
                        dirty = true;
                    }
                }
                if dirty {
                    self.hw.flush().await?;
                }
            }
            Output::Control(HubControl::Brightness(level)) => {
                self.brightness = level.min(100);
                if !self.hardware_sleeping {
                    self.hw.set_brightness(self.brightness).await?;
                }
            }
            Output::Control(HubControl::AdjustBrightness(delta)) => {
                if self.peers.len() == 1 && profile == Profile::Mk2 {
                    self.brightness =
                        (i16::from(self.brightness) + i16::from(delta)).clamp(5, 100) as u8;
                    self.sleeping.remove(&profile);
                    if !self.hardware_sleeping {
                        self.hw.set_brightness(self.brightness).await?;
                    }
                    self.reconcile(&self.peers.clone()).await?;
                }
            }
            Output::Control(command) => {
                if matches!(command, HubControl::Sleep) {
                    self.sleeping.insert(profile);
                } else {
                    self.sleeping.remove(&profile);
                }
                self.reconcile(&self.peers.clone()).await?;
            }
        }
        Ok(())
    }

    pub(super) async fn shutdown(mut self, failure: Option<String>) {
        // Retain the port until HID shutdown completes. A promoted worker can then safely open USB.
        self.hw.shutdown().await;
        drop(self.hw);
        let message = match failure {
            Some(reason) => Reply::HardwareDisconnected { reason },
            None => Reply::MasterClosing,
        };
        for (_, writer) in self.writers.values_mut() {
            let _ = send(writer, &message).await;
        }
        // Let healthy clients close their TCP side first so TIME_WAIT does not pin the hub port.
        let _ = timeout(Duration::from_millis(150), async {
            while !self.writers.is_empty() {
                match self.listener.incoming.recv().await {
                    Some(Remote::Leave(id, p))
                        if self
                            .writers
                            .get(&p)
                            .is_some_and(|(current, _)| *current == id) =>
                    {
                        self.writers.remove(&p);
                    }
                    None => break,
                    _ => {}
                }
            }
        })
        .await;
        self.listener.stop().await;
    }
}
