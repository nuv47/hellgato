use super::*;
use image::{codecs::jpeg::JpegEncoder, Rgb, RgbImage};
use std::{collections::HashMap, sync::Mutex};
use DeviceStateUpdate::*;
use Profile::*;

#[test]
fn routes_each_physical_control_to_one_owner() {
    for (peers, keys, high_keys, strip, press, twist) in [
        (vec![Mk2], Mk2, Some(Mk2), Mk2, None, Mk2),
        (vec![Plus], Plus, None, Plus, Some(Plus), Plus),
        (vec![Mk2, Plus], Mk2, Some(Mk2), Plus, Some(Plus), Plus),
        (vec![Xl], Xl, Some(Xl), Xl, Some(Xl), Xl),
    ] {
        let peers = peers.into_iter().collect();
        for i in 0..18 {
            let owner = if i < 10 {
                Some(keys)
            } else if i < 15 {
                high_keys
            } else {
                Some(strip)
            };
            assert_eq!(tile_owner(i, &peers), owner);
            let input_owner = if i < 15 { owner } else { None };
            for input in [ButtonDown(i), ButtonUp(i)] {
                assert_eq!(route_update(&input, &peers), input_owner);
            }
        }
        for e in 0..4 {
            for input in [EncoderDown(e), EncoderUp(e)] {
                assert_eq!(
                    route_update(&input, &peers),
                    if e < 3 { press } else { None }
                );
            }
            assert_eq!(
                route_update(&EncoderTwist(e, -1), &peers),
                (e == 2).then_some(twist)
            );
        }
    }
}

#[derive(Default)]
struct Observation {
    opens: usize,
    closed: usize,
    brightness: u8,
    tiles: HashMap<u8, u8>,
    pending: HashMap<u8, u8>,
    input: Option<mpsc::UnboundedSender<BackendEvent>>,
}

#[derive(Default)]
struct MockHubHardware(Mutex<Observation>);

impl HubHardware for MockHubHardware {
    fn firmware(&self) -> &str {
        "mock-N1"
    }

    fn set_tile(
        &self,
        idx: u8,
        format: MirajazzImageFormat,
        image: DynamicImage,
    ) -> HubFuture<'_, Result<()>> {
        Box::pin(async move {
            assert_eq!(
                format.size,
                (image.width() as usize, image.height() as usize)
            );
            let value = image.into_rgb8().get_pixel(0, 0)[0];
            self.0.lock().unwrap().pending.insert(idx, value);
            Ok(())
        })
    }

    fn flush(&self) -> HubFuture<'_, Result<()>> {
        Box::pin(async {
            let mut state = self.0.lock().unwrap();
            let pending = std::mem::take(&mut state.pending);
            state.tiles.extend(pending);
            Ok(())
        })
    }

    fn set_brightness(&self, level: u8) -> HubFuture<'_, Result<()>> {
        Box::pin(async move {
            self.0.lock().unwrap().brightness = level;
            Ok(())
        })
    }

    fn keep_alive(&self) -> HubFuture<'_, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn shutdown(&self) -> HubFuture<'_, ()> {
        Box::pin(async {
            let mut state = self.0.lock().unwrap();
            state.closed += 1;
            state.input = None;
        })
    }
}

impl MockHubHardware {
    fn opener(self: &Arc<Self>) -> HardwareOpener {
        let hardware = self.clone();
        Arc::new(move |level| {
            let hardware = hardware.clone();
            Box::pin(async move {
                let (tx, rx) = mpsc::unbounded_channel();
                {
                    let mut state = hardware.0.lock().unwrap();
                    assert_eq!(state.opens, state.closed, "two workers opened USB");
                    state.opens += 1;
                    state.brightness = level;
                    state.input = Some(tx);
                }
                Ok((hardware as Arc<dyn HubHardware>, rx))
            })
        })
    }

    fn input(&self, input: DeviceStateUpdate) {
        self.0
            .lock()
            .unwrap()
            .input
            .as_ref()
            .unwrap()
            .send(BackendEvent::Update(input))
            .unwrap();
    }

    async fn wait(&self, predicate: impl Fn(&Observation) -> bool) {
        timeout(Duration::from_secs(5), async {
            while !predicate(&self.0.lock().unwrap()) {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("timed out waiting for committed hardware state");
    }
}

fn frame(profile: Profile, shade: u8) -> Vec<u8> {
    let (w, h) = profile.canvas();
    let image = RgbImage::from_pixel(w, h, Rgb([shade; 3]));
    let mut jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg, 100)
        .encode_image(&image)
        .unwrap();
    jpeg
}

fn config() -> HubConfig {
    let sockets: Vec<_> = (0..3)
        .map(|_| std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap())
        .collect();
    HubConfig {
        ports: sockets
            .iter()
            .map(|s| s.local_addr().unwrap().port())
            .collect(),
        secret: "loopback-test-key".into(),
    }
}

async fn input(session: &mut SharedHubSession) -> DeviceStateUpdate {
    timeout(Duration::from_secs(3), async {
        loop {
            let updates = session.poll().unwrap();
            if !updates.is_empty() {
                assert_eq!(updates.len(), 1);
                return updates[0];
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap()
}

#[test]
fn shared_usb_arbitrates_and_replays_plus_after_master_closes() {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let hw = Arc::new(MockHubHardware::default());
            let config = config();
            let open =
                |profile| connect_or_host(config.clone(), "mock".into(), profile, 52, hw.opener());
            let mut mk2 = open(Mk2).await.unwrap();
            mk2.frame(&frame(Mk2, 40)).await.unwrap();
            let mut wrong = config.clone();
            wrong.secret = "other-key".into();
            let error = connect_or_host(wrong, "mock".into(), Plus, 52, hw.opener())
                .await
                .err()
                .unwrap();
            assert_eq!(error.code, "ERR_HUB_AUTH");
            let mut plus = open(Plus).await.unwrap();
            assert_eq!(plus.firmware, "mock-N1");
            for conflict in [Xl, Mk2, Plus] {
                assert_eq!(open(conflict).await.err().unwrap().code, "ERR_DEVICE_BUSY");
            }
            plus.frame(&frame(Plus, 180)).await.unwrap();
            hw.wait(|s| (15..18).all(|i| s.tiles.get(&i) == Some(&180)))
                .await;
            {
                let s = hw.0.lock().unwrap();
                assert_eq!(s.opens, 1);
                assert!((0..15).all(|i| s.tiles.get(&i) == Some(&40)));
            }
            hw.input(ButtonDown(12));
            hw.input(EncoderTwist(2, 1));
            assert!(matches!(input(&mut mk2).await, ButtonDown(12)));
            assert!(matches!(input(&mut plus).await, EncoderTwist(2, 1)));
            assert!(mk2.poll().unwrap().is_empty());
            assert!(plus.poll().unwrap().is_empty());

            mk2.control(HubControl::Sleep).await.unwrap();
            mk2.control(HubControl::AdjustBrightness(10)).await.unwrap();
            assert_eq!(hw.0.lock().unwrap().brightness, 52);
            plus.control(HubControl::Brightness(64)).await.unwrap();
            plus.control(HubControl::Sleep).await.unwrap();
            hw.wait(|s| s.brightness == 0).await;
            plus.frame(&frame(Plus, 200)).await.unwrap();
            plus.control(HubControl::Wake).await.unwrap();
            hw.wait(|s| s.brightness == 64 && s.tiles.get(&17) == Some(&200))
                .await;

            mk2.close().await.unwrap();
            assert_eq!(hw.0.lock().unwrap().closed, 1);
            hw.wait(|s| {
                s.opens == 2
                    && s.brightness == 64
                    && (0..10).chain(15..18).all(|i| s.tiles.get(&i) == Some(&200))
                    && (10..15).all(|i| s.tiles.get(&i) == Some(&0))
            })
            .await;
            hw.input(ButtonDown(9));
            assert!(matches!(input(&mut plus).await, ButtonDown(9)));

            // Reverse the opening order, then detach a client. Its cached competitor regains keys.
            let mk2 = open(Mk2).await.unwrap();
            hw.wait(|s| (0..15).all(|i| s.tiles.get(&i) == Some(&0)))
                .await;
            mk2.frame(&frame(Mk2, 40)).await.unwrap();
            hw.wait(|s| s.tiles.get(&14) == Some(&40)).await;
            mk2.close().await.unwrap();
            hw.wait(|s| s.tiles.get(&0) == Some(&200) && s.tiles.get(&14) == Some(&0))
                .await;
            plus.close().await.unwrap();
            assert_eq!(hw.0.lock().unwrap().closed, 2);
        });
}

#[test]
fn ports_are_stable_distinct_and_device_specific() {
    let ports = candidate_ports("alpha");
    assert_eq!(ports, candidate_ports("alpha"));
    assert_ne!(ports, candidate_ports("beta"));
    assert_eq!(ports.iter().collect::<HashSet<_>>().len(), 8);
    assert!(ports.iter().all(|p| (54000..62000).contains(p)));
}

#[test]
fn eof_retries_five_times_and_reports_a_disconnect() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let config = HubConfig {
                ports: vec![listener.local_addr().unwrap().port()],
                secret: "test".into(),
            };
            let (crash, crashed) = oneshot::channel();
            let secret = config.secret.clone();
            let server = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let (reader, mut writer) = stream.into_split();
                let mut lines = Lines::new(reader);
                let Request::Probe { nonce, .. } = lines.read().await.unwrap() else {
                    panic!("expected probe")
                };
                send(
                    &mut writer,
                    &Reply::Proof {
                        proof: proof(&secret, "mock", &nonce),
                    },
                )
                .await
                .unwrap();
                assert!(matches!(
                    lines.read().await.unwrap(),
                    Request::Hello { profile: Plus, .. }
                ));
                send(
                    &mut writer,
                    &Reply::Welcome {
                        firmware: "test".into(),
                    },
                )
                .await
                .unwrap();
                let _ = crashed.await;
                // Simulate process death: no MasterClosing, no remaining listener.
            });
            let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let count = attempts.clone();
            let opener: HardwareOpener = Arc::new(move |_| {
                count.fetch_add(1, Ordering::Relaxed);
                Box::pin(async { Err(hub_error("mock USB missing")) })
            });
            // Supply a second candidate so an OS-retained TCP port cannot mask a hardware-open attempt.
            let mut config = config;
            let other = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            config.ports.push(other.local_addr().unwrap().port());
            drop(other);
            let mut plus = connect_or_host(config, "mock".into(), Plus, 50, opener)
                .await
                .unwrap();
            crash.send(()).unwrap();
            server.await.unwrap();
            let error = timeout(Duration::from_secs(8), async {
                loop {
                    if let Err(e) = plus.poll() {
                        break e;
                    }
                    sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
            assert_eq!(error.code, "ERR_USB_DISCONNECTED");
            assert!(error.message.contains("mock USB missing"));
            assert_eq!(attempts.load(Ordering::Relaxed), 5);
            plus.close().await.unwrap();
        });
}

#[test]
fn reconnect_replays_xl_and_rejects_shared_profiles() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let hw = Arc::new(MockHubHardware::default());
            let cache = Arc::default();
            let config = config();
            let open = || {
                open_cached(
                    config.clone(),
                    "mock".into(),
                    Xl,
                    50,
                    hw.opener(),
                    Arc::clone(&cache),
                )
            };
            let xl = open().await.unwrap();
            xl.frame(&frame(Xl, 90)).await.unwrap();
            for profile in [Mk2, Plus, Xl] {
                let err = connect_or_host(config.clone(), "mock".into(), profile, 50, hw.opener())
                    .await
                    .err()
                    .unwrap();
                assert_eq!(err.code, "ERR_DEVICE_BUSY");
            }
            xl.close().await.unwrap();
            hw.0.lock().unwrap().tiles.clear();
            let xl = open().await.unwrap();
            hw.wait(|s| (0..18).all(|i| s.tiles.get(&i) == Some(&90)))
                .await;
            xl.close().await.unwrap();
        });
}

#[test]
fn releasing_an_unrelated_port_does_not_create_a_second_master() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            use tokio::io::AsyncWriteExt;
            let unrelated = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let mut config = config();
            config
                .ports
                .insert(0, unrelated.local_addr().unwrap().port());
            let probe = tokio::spawn(async move {
                let (stream, _) = unrelated.accept().await.unwrap();
                let (reader, mut writer) = stream.into_split();
                let mut lines = Lines::new(reader);
                assert!(matches!(lines.read().await.unwrap(), Request::Probe { .. }));
                writer.write_all(b"unrelated service\n").await.unwrap();
            });
            let hw = Arc::new(MockHubHardware::default());
            let open =
                |profile| connect_or_host(config.clone(), "mock".into(), profile, 55, hw.opener());
            let master = open(Plus).await.unwrap();
            probe.await.unwrap();
            let client = open(Mk2).await.unwrap();
            assert_eq!(hw.0.lock().unwrap().opens, 1);
            client.close().await.unwrap();
            master.close().await.unwrap();
        });
}

#[test]
fn sleeping_client_retries_promotion_and_wakes_from_its_cached_frame() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let hw = Arc::new(MockHubHardware::default());
            let config = config();
            let plus = connect_or_host(config.clone(), "mock".into(), Plus, 55, hw.opener())
                .await
                .unwrap();
            let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let count = attempts.clone();
            let open = hw.opener();
            let retry_once: HardwareOpener = Arc::new(move |level| {
                if count.fetch_add(1, Ordering::Relaxed) == 0 {
                    Box::pin(async { Err(hub_error("USB release pending")) })
                } else {
                    open(level)
                }
            });
            let mk2 = connect_or_host(config, "mock".into(), Mk2, 75, retry_once)
                .await
                .unwrap();
            mk2.frame(&frame(Mk2, 120)).await.unwrap();
            mk2.control(HubControl::Sleep).await.unwrap();
            plus.close().await.unwrap();
            hw.wait(|s| s.opens == 2 && s.brightness == 0).await;
            assert_eq!(attempts.load(Ordering::Relaxed), 2);
            mk2.control(HubControl::AdjustBrightness(5)).await.unwrap();
            hw.wait(|s| s.brightness == 80 && (0..18).all(|i| s.tiles.get(&i) == Some(&120)))
                .await;
            mk2.control(HubControl::AdjustBrightness(i8::MIN))
                .await
                .unwrap();
            assert_eq!(hw.0.lock().unwrap().brightness, 5);
            mk2.control(HubControl::AdjustBrightness(i8::MAX))
                .await
                .unwrap();
            assert_eq!(hw.0.lock().unwrap().brightness, 100);
            mk2.close().await.unwrap();
        });
}

#[test]
fn concurrent_key_creation_publishes_one_complete_key() {
    let dir = std::env::temp_dir().join(format!(
        "n1-key-test-{}",
        hex(&random_bytes().unwrap()[..12])
    ));
    let path = dir.join("hub.key");
    let start = std::sync::Barrier::new(4);
    let keys = std::thread::scope(|scope| {
        let readers: Vec<_> = (0..4)
            .map(|_| {
                scope.spawn(|| {
                    start.wait();
                    load_key(&path).unwrap()
                })
            })
            .collect();
        readers
            .into_iter()
            .map(|t| t.join().unwrap())
            .collect::<Vec<_>>()
    });
    let matched = keys.iter().all(|key| key.len() == 64 && key == &keys[0]);
    fs::remove_file(path).unwrap();
    fs::remove_dir(dir).unwrap();
    assert!(matched);
}
