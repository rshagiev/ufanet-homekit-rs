use crate::{
    media::{CameraSource, ReturnAudio},
    protocol::{Command, Endpoints, Selection, SessionId, Setup},
};
use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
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
    time::{Instant, sleep_until},
};

pub const EMPTY_SETUP: &str = "AgEC";
pub const EMPTY_SELECTION: &str = "AQMCAQI=";
const PREPARE_FOR: Duration = Duration::from_secs(15);
const STARTUP: Duration = Duration::from_secs(40);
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
        let target = offer.video.ip();
        let allowed = matches!(target, IpAddr::V4(ip) if ip.is_private() || (ip.is_loopback() && self.address.is_loopback()));
        if !allowed {
            return Err("camera controller must use a private IPv4 address".into());
        }

        let mut state = self.state.lock().await;
        if !state.enabled {
            return Err("camera streaming is disabled".into());
        }
        if state.slot.is_some() {
            state.reply = offer.busy();
            return Ok(());
        }
        let video = UdpSocket::bind((self.address, 0)).await?;
        let audio = UdpSocket::bind((self.address, 0)).await?;
        let mut sync_sources = [0; 8];
        getrandom::fill(&mut sync_sources).map_err(|_| "could not allocate media identifiers")?;
        let endpoints = Endpoints {
            address: self.address.into(),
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
        Ok(())
    }

    pub async fn select(self: &Arc<Self>, value: &str) -> Result<(), Error> {
        let selection = Selection::parse(value, false)?;
        let id = selection.session;
        let mut state = self.state.lock().await;
        let slot = state
            .slot
            .as_ref()
            .ok_or("camera has no prepared session")?;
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

        let Some(Slot::Prepared(ready, _timer)) = state.slot.take() else {
            unreachable!()
        };
        let media = match self
            .source
            .ffmpeg(&ready.offer, &ready.endpoints, &selection)
        {
            Ok(media) => media,
            Err(error) => {
                self.reset(&mut state);
                return Err(error.into());
            }
        };
        // The microphone decoder takes ownership of the port named in the SDP.
        drop(ready.audio);
        let child = match ffmpeg(&self.ffmpeg, media.outbound, false) {
            Ok(child) => child,
            Err(error) => {
                self.reset(&mut state);
                return Err(error);
            }
        };
        let ffmpeg = self.ffmpeg.clone();
        let controller = Arc::downgrade(self);
        let inactivity =
            Duration::from_secs_f32(media.rtcp_idle_seconds).max(Duration::from_secs(8));
        let target = ready.offer.video;
        let video = ready.video;
        let playback = Task(tokio::spawn(async move {
            supervise(child, &ffmpeg, video, target, media.microphone, inactivity).await;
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

async fn supervise(
    mut child: Child,
    path: &Path,
    video: UdpSocket,
    target: SocketAddr,
    microphone: Option<ReturnAudio>,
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
    let mut packet = [0; 1536];
    let mut initialized = false;
    let mut until = Instant::now() + STARTUP;
    loop {
        tokio::select! {
            line = lines.next_line() => {
                let Ok(Some(line)) = line else { break; };
                if !initialized && progress(&line).is_some_and(|time| time > 0) {
                    initialized = true;
                    until = Instant::now() + inactivity;
                }
            }
            received = video.recv_from(&mut packet) => {
                let Ok((size, peer)) = received else { break; };
                if size >= 8 && peer.ip() == target.ip() && packet[0] >> 6 == 2 && (192..=223).contains(&packet[1]) {
                    until = Instant::now() + inactivity;
                }
            }
            activity = mic.changed(), if mic_enabled => {
                if activity.is_ok() {
                    until = *mic.borrow_and_update() + inactivity;
                } else {
                    mic_enabled = false;
                }
            }
            _ = sleep_until(until) => break,
        }
    }
    let _ = child.kill().await;
}
