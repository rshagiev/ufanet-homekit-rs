use crate::{
    media::{CameraSource, ReturnAudio},
    protocol::{Command, Endpoints, Selection, SessionId, Setup},
};
use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UdpSocket,
    process::{Child, Command as Process},
    sync::{Mutex, watch},
    task::JoinHandle,
    time::{Instant, sleep_until, timeout},
};

pub const EMPTY_SETUP: &str = "AgEC";
pub const EMPTY_SELECTION: &str = "AQMCAQI=";
const PREPARE_FOR: Duration = Duration::from_secs(15);
const STARTUP: Duration = Duration::from_secs(40);
const FAST_STARTUP: Duration = Duration::from_secs(6);
type Error = Box<dyn std::error::Error + Send + Sync>;

pub struct CameraStream {
    source: CameraSource,
    ffmpeg: PathBuf,
    address: Ipv4Addr,
    state: Mutex<State>,
    status: watch::Sender<u8>,
}

struct State {
    enabled: bool,
    reply: String,
    selected: String,
    slot: Option<Slot>,
}

enum Slot {
    Prepared(Box<Prepared>, Task),
    Playing { id: SessionId, _task: Task },
}

struct Prepared {
    offer: Setup,
    endpoints: Endpoints,
    video: UdpSocket,
    audio: UdpSocket,
}

struct MediaTransport {
    video: UdpSocket,
    audio: UdpSocket,
    video_input: UdpSocket,
    audio_input: UdpSocket,
    video_target: SocketAddr,
    audio_target: SocketAddr,
}

impl MediaTransport {
    async fn forward(
        input: &UdpSocket,
        output: &UdpSocket,
        target: SocketAddr,
        buffer: &mut [u8],
    ) -> std::io::Result<bool> {
        let length = input.recv(buffer).await?;
        output.send_to(&buffer[..length], target).await?;
        Ok(length >= 12 && buffer[0] >> 6 == 2 && !(192..=223).contains(&buffer[1]))
    }
}

struct Task(JoinHandle<()>);

impl Drop for Task {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Slot {
    fn id(&self) -> SessionId {
        match self {
            Self::Prepared(s, _) => s.offer.session,
            Self::Playing { id, .. } => *id,
        }
    }
}

impl CameraStream {
    pub fn new(
        source: CameraSource,
        ffmpeg: PathBuf,
        address: Ipv4Addr,
        enabled: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            source,
            ffmpeg,
            address,
            state: Mutex::new(State {
                enabled,
                reply: EMPTY_SETUP.into(),
                selected: EMPTY_SELECTION.into(),
                slot: None,
            }),
            status: watch::channel(if enabled { 0 } else { 2 }).0,
        })
    }

    pub fn subscribe(&self) -> watch::Receiver<u8> {
        self.status.subscribe()
    }

    pub fn streaming_status(&self) -> u8 {
        *self.status.borrow()
    }

    pub async fn reply(&self) -> String {
        self.state.lock().await.reply.clone()
    }

    pub async fn selected(&self) -> String {
        self.state.lock().await.selected.clone()
    }

    pub async fn enabled(&self) -> bool {
        self.state.lock().await.enabled
    }

    pub async fn set_enabled(&self, enabled: bool) {
        let mut state = self.state.lock().await;
        if state.enabled != enabled {
            state.enabled = enabled;
            self.reset(&mut state);
        }
    }

    fn reset(&self, state: &mut State) {
        state.slot = None;
        state.reply = EMPTY_SETUP.into();
        state.selected = EMPTY_SELECTION.into();
        self.status.send_replace(if state.enabled { 0 } else { 2 });
    }

    pub async fn prepare(self: &Arc<Self>, value: &str) -> Result<(), Error> {
        let offer = Setup::parse(value)?;
        let family = if offer.video.is_ipv6() {
            "IPv6"
        } else {
            "IPv4"
        };
        eprintln!("Ufanet camera Setup Endpoints requested: {family}");
        let address = media_address(self.address, offer.video).await?;

        let mut state = self.state.lock().await;
        if !state.enabled {
            return Err("camera streaming is disabled".into());
        }
        if state.slot.is_some() {
            state.reply = offer.busy();
            return Ok(());
        }
        let video = UdpSocket::bind((address, 0)).await?;
        let audio = UdpSocket::bind((address, 0)).await?;
        let mut sync_sources = [0; 8];
        getrandom::fill(&mut sync_sources).map_err(|_| "could not allocate media identifiers")?;
        let endpoints = Endpoints {
            address,
            video_port: video.local_addr()?.port(),
            audio_port: audio.local_addr()?.port(),
            video_ssrc: (u32::from_le_bytes(sync_sources[..4].try_into()?) & 0x7fff_ffff).max(1),
            audio_ssrc: (u32::from_le_bytes(sync_sources[4..].try_into()?) & 0x7fff_ffff).max(1),
        };
        let reply = offer.accepted(&endpoints)?;
        let controller = Arc::downgrade(self);
        let session = offer.session;
        let expiry = Instant::now() + PREPARE_FOR;
        let timer = Task(tokio::spawn(async move {
            sleep_until(expiry).await;
            if let Some(controller) = controller.upgrade() {
                let mut state = controller.state.lock().await;
                if matches!(&state.slot, Some(Slot::Prepared(ready, _)) if ready.offer.session == session)
                {
                    controller.reset(&mut state);
                }
            }
        }));
        state.reply = reply;
        state.slot = Some(Slot::Prepared(
            Box::new(Prepared {
                offer,
                endpoints,
                video,
                audio,
            }),
            timer,
        ));
        self.status.send_replace(1);
        eprintln!("Ufanet camera Setup Endpoints accepted: {family}");
        Ok(())
    }

    pub async fn select(self: &Arc<Self>, value: &str) -> Result<(), Error> {
        let mut state = self.state.lock().await;
        let slot = state
            .slot
            .as_ref()
            .ok_or("camera has no prepared session")?;
        let ipv6 = matches!(slot, Slot::Prepared(ready, _) if ready.offer.video.is_ipv6());
        let selection = Selection::parse(value, ipv6)?;
        let id = selection.session;
        if id != slot.id() {
            return Err("camera command does not match the active session".into());
        }
        match (&selection.command, slot) {
            (Command::Stop, _) => {
                self.reset(&mut state);
                return Ok(());
            }
            (Command::Reconfigure { .. }, Slot::Playing { .. }) => {
                // H.264 uses the source dimensions and bitrate when copied.
                state.selected = value.to_owned();
                return Ok(());
            }
            (Command::Start { .. }, Slot::Prepared(..)) => {}
            _ => return Err("camera command is invalid in this session state".into()),
        }

        let video_input = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let audio_input = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let decoder_input = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let video_address = video_input.local_addr()?;
        let audio_address = audio_input.local_addr()?;
        let decoder_address = decoder_input.local_addr()?;
        let Some(Slot::Prepared(ready, _timer)) = state.slot.take() else {
            unreachable!()
        };
        let media = match self.source.ffmpeg(
            &ready.offer,
            &ready.endpoints,
            &selection,
            video_address,
            audio_address,
            decoder_address.port(),
        ) {
            Ok(media) => media,
            Err(error) => {
                self.reset(&mut state);
                return Err(error.into());
            }
        };
        drop(decoder_input);
        let child = match ffmpeg(&self.ffmpeg, media.outbound, false) {
            Ok(child) => child,
            Err(error) => {
                self.reset(&mut state);
                return Err(error);
            }
        };
        eprintln!("Ufanet camera FFmpeg started: live MP4");
        if let Command::Start { audio, .. } = &selection.command {
            eprintln!(
                "Ufanet camera audio negotiated: {} Hz, {} ms",
                audio.sample_rate, audio.packet_time
            );
        }
        let ffmpeg = self.ffmpeg.clone();
        let controller = Arc::downgrade(self);
        let inactivity =
            Duration::from_secs_f32(media.rtcp_idle_seconds).max(Duration::from_secs(8));
        // Keep the advertised UDP ports for both media and returning control packets.
        let transport = MediaTransport {
            video: ready.video,
            audio: ready.audio,
            video_input,
            audio_input,
            video_target: ready.offer.video,
            audio_target: ready.offer.audio,
        };
        let playback = Task(tokio::spawn(async move {
            supervise(
                child,
                &ffmpeg,
                transport,
                media.hls,
                media.microphone,
                decoder_address,
                inactivity,
            )
            .await;
            if let Some(controller) = controller.upgrade() {
                let mut state = controller.state.lock().await;
                if matches!(&state.slot, Some(Slot::Playing { id: session, .. }) if *session == id)
                {
                    controller.reset(&mut state);
                }
            }
        }));
        state.slot = Some(Slot::Playing {
            id,
            _task: playback,
        });
        state.selected = value.to_owned();
        Ok(())
    }
}

fn ffmpeg(path: &Path, args: Vec<String>, microphone: bool) -> Result<Child, Error> {
    Ok(Process::new(path)
        .args(args)
        .stdin(if microphone {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?)
}

async fn decode_microphone(path: PathBuf, media: ReturnAudio, active: watch::Sender<Instant>) {
    let Ok(mut child) = ffmpeg(&path, media.args, true) else {
        eprintln!("Rust camera microphone decoder could not start");
        return;
    };
    let Some(mut input) = child.stdin.take() else {
        return;
    };
    if input.write_all(media.sdp.as_bytes()).await.is_err() {
        return;
    }
    drop(input);

    let Some(output) = child.stdout.take() else {
        return;
    };
    let mut lines = BufReader::new(output).lines();
    let mut last = 0;
    while let Ok(Some(line)) = lines.next_line().await {
        if let Some(time) = progress(&line).filter(|time| *time > last) {
            last = time;
            active.send_replace(Instant::now());
        }
    }
}

fn progress(line: &str) -> Option<u64> {
    line.strip_prefix("out_time_us=")?.parse().ok()
}

async fn media_address(bind: Ipv4Addr, target: SocketAddr) -> Result<IpAddr, Error> {
    match target.ip() {
        IpAddr::V4(ip) if ip.is_private() || (ip.is_loopback() && bind.is_loopback()) => {
            Ok(bind.into())
        }
        IpAddr::V6(ip) if ip.is_unique_local() || (ip.is_loopback() && bind.is_loopback()) => {
            let route = UdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0)).await?;
            route.connect(target).await?;
            let local = route.local_addr()?.ip();
            if matches!(local, IpAddr::V6(ip) if ip.is_unique_local() || (ip.is_loopback() && bind.is_loopback()))
            {
                Ok(local)
            } else {
                Err("camera has no private IPv6 source address".into())
            }
        }
        _ => Err("camera controller must use a private IPv4 or IPv6 ULA address".into()),
    }
}

async fn supervise(
    mut child: Child,
    path: &Path,
    transport: MediaTransport,
    hls: Vec<String>,
    microphone: Option<ReturnAudio>,
    decoder_address: SocketAddr,
    inactivity: Duration,
) {
    let Some(output) = child.stdout.take() else {
        return;
    };
    let mut lines = BufReader::new(output).lines();
    let (updates, mut mic) = watch::channel(Instant::now());
    let _decoder =
        microphone.map(|media| Task(tokio::spawn(decode_microphone(path.into(), media, updates))));
    let mut mic_enabled = _decoder.is_some();
    let mut video_packet = [0; 2048];
    let mut audio_packet = [0; 2048];
    let mut feedback = [0; 2048];
    let mut talk = [0; 2048];
    let mut initialized = false;
    let mut sent_video = false;
    let mut received_rtcp = false;
    let mut started = Instant::now();
    let mut until = started + FAST_STARTUP;
    let mut fallback = Some(hls);
    loop {
        let ended = tokio::select! {
            line = lines.next_line() => {
                match line {
                    Ok(Some(line)) => {
                        if !initialized && progress(&line).is_some_and(|time| time > 0) {
                            initialized = true;
                            eprintln!("Ufanet camera first media after {} ms", started.elapsed().as_millis());
                            until = Instant::now() + inactivity;
                        }
                        false
                    }
                    _ => {
                        if let Ok(Ok(status)) = timeout(Duration::from_millis(250), child.wait()).await {
                            eprintln!("Ufanet camera FFmpeg exited: {status}; sent_media={initialized}");
                        }
                        true
                    }
                }
            }
            result = MediaTransport::forward(&transport.video_input, &transport.video, transport.video_target, &mut video_packet) => {
                match result {
                    Ok(true) if !sent_video => {
                        sent_video = true;
                        until = Instant::now() + inactivity;
                        eprintln!("Ufanet camera first video packet forwarded after {} ms", started.elapsed().as_millis());
                    }
                    Ok(_) => {}
                    Err(error) => {
                        eprintln!("Ufanet camera video UDP forward failed: {}", error.kind());
                        break;
                    }
                }
                // A new encoder would start a second SRTP sequence on these sockets.
                fallback = None;
                false
            }
            result = MediaTransport::forward(&transport.audio_input, &transport.audio, transport.audio_target, &mut audio_packet) => {
                if let Err(error) = result {
                    eprintln!("Ufanet camera audio UDP forward failed: {}", error.kind());
                    break;
                }
                fallback = None;
                false
            }
            received = transport.video.recv_from(&mut feedback) => {
                let Ok((size, peer)) = received else { break; };
                if size >= 8 && peer.ip() == transport.video_target.ip() && feedback[0] >> 6 == 2 && (192..=223).contains(&feedback[1]) {
                    if !received_rtcp {
                        received_rtcp = true;
                        eprintln!("Ufanet camera first video RTCP feedback");
                    }
                    if sent_video {
                        until = Instant::now() + inactivity;
                    }
                }
                false
            }
            received = transport.audio.recv_from(&mut talk) => {
                let Ok((size, peer)) = received else { break; };
                if mic_enabled && size >= 8 && peer.ip() == transport.audio_target.ip() && talk[0] >> 6 == 2 {
                    let _ = transport.audio_input.send_to(&talk[..size], decoder_address).await;
                }
                false
            }
            activity = mic.changed(), if mic_enabled => {
                if activity.is_ok() {
                    let active = *mic.borrow_and_update();
                    if sent_video {
                        until = active + inactivity;
                    }
                } else {
                    mic_enabled = false;
                }
                false
            }
            _ = sleep_until(until) => {
                eprintln!("Ufanet camera stream timed out; sent_video={sent_video}; rtcp={received_rtcp}");
                true
            },
        };
        if !ended {
            continue;
        }
        let Some(hls) = fallback.take() else {
            break;
        };
        let _ = child.kill().await;
        // Discard any queued packets from the failed encoder before starting another.
        while transport.video_input.try_recv(&mut video_packet).is_ok() {}
        while transport.audio_input.try_recv(&mut audio_packet).is_ok() {}
        let Ok(next) = ffmpeg(path, hls, false) else {
            break;
        };
        child = next;
        let Some(output) = child.stdout.take() else {
            break;
        };
        lines = BufReader::new(output).lines();
        initialized = false;
        started = Instant::now();
        until = started + STARTUP;
        eprintln!("Ufanet camera FFmpeg started: HLS fallback");
    }
    let _ = child.kill().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn forwards_media_from_the_advertised_udp_port() {
        let bind = (Ipv4Addr::LOCALHOST, 0);
        let encoder = UdpSocket::bind(bind).await.unwrap();
        let input = UdpSocket::bind(bind).await.unwrap();
        let advertised = UdpSocket::bind(bind).await.unwrap();
        let controller = UdpSocket::bind(bind).await.unwrap();
        let packet = [0x80, 99, 0, 1, 0, 0, 0, 4, 0, 0, 0, 8, 0x11];
        encoder
            .send_to(&packet, input.local_addr().unwrap())
            .await
            .unwrap();
        let mut buffer = [0; 128];
        assert!(
            timeout(
                Duration::from_secs(1),
                MediaTransport::forward(
                    &input,
                    &advertised,
                    controller.local_addr().unwrap(),
                    &mut buffer,
                )
            )
            .await
            .unwrap()
            .unwrap()
        );
        let (size, from) = timeout(Duration::from_secs(1), controller.recv_from(&mut buffer))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(from, advertised.local_addr().unwrap());
        assert_eq!(&buffer[..size], &packet);
    }

    #[tokio::test]
    async fn uses_the_route_family_and_limits_the_controller_to_local_networks() {
        let fixture = Ipv4Addr::LOCALHOST;
        assert_eq!(
            media_address(fixture, "127.0.0.1:50000".parse().unwrap())
                .await
                .unwrap(),
            IpAddr::V4(fixture)
        );
        assert_eq!(
            media_address(fixture, "[::1]:50000".parse().unwrap())
                .await
                .unwrap(),
            IpAddr::V6(Ipv6Addr::LOCALHOST)
        );
        assert!(
            media_address(fixture, "[2001:db8::1]:50000".parse().unwrap())
                .await
                .is_err()
        );
        assert!(
            media_address(
                Ipv4Addr::new(192, 168, 50, 12),
                "[::1]:50000".parse().unwrap()
            )
            .await
            .is_err()
        );
    }
}
