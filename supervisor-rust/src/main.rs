use nix::{
    sys::signal::{Signal, killpg},
    unistd::Pid,
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    fs::{File, OpenOptions},
    net::{Ipv4Addr, SocketAddr, TcpListener},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpStream,
    process::{Child, Command},
    signal::unix::{SignalKind, signal},
    time::{sleep, timeout},
};

type Error = Box<dyn std::error::Error + Send + Sync>;
type Cameras = BTreeMap<String, String>;
const STATE: &str = "/var/lib/ufanet";
const RUNTIME: &str = "/var/lib/ufanet/homebridge";
const MEDIA: &str = "/ufanet/ufanet-media";
const FCM: &str = "/ufanet/ufanet-fcm";
const CAMERA: &str = "/ufanet/ufanet-camera";

fn ref_ok(value: &str) -> bool {
    value.len() == 12
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn prefs(root: &Path, cameras: &Cameras) -> Result<BTreeSet<String>, Error> {
    let refs: BTreeSet<_> = cameras.values().cloned().collect();
    let expected = refs.len() == 2 && refs.iter().all(|value| ref_ok(value));
    if !expected || cameras.len() != 2 || cameras.keys().any(|number| number.is_empty()) {
        return Err("expected the two existing Ufanet cameras".into());
    }
    let layout: Value = serde_json::from_reader(File::open(root.join("go-locks/layout.json"))?)?;
    let locks: BTreeSet<_> = layout["refs"]
        .as_object()
        .ok_or("missing Ufanet lock mapping")?
        .values()
        .map(|entry| entry.as_str().unwrap_or_default().to_owned())
        .collect();
    if refs != locks {
        return Err("Ufanet camera and lock references do not match".into());
    }
    Ok(refs)
}

fn validate_cameras(config: &Value, refs: &BTreeSet<String>) -> Result<(), Error> {
    if config["bridge"]["port"] != 51868 {
        return Err("unexpected Ufanet camera bridge".into());
    }
    let platforms = config["platforms"]
        .as_array()
        .ok_or("missing Ufanet platforms")?;
    let [platform] = platforms.as_slice() else {
        return Err("expected the independent Ufanet camera bridge".into());
    };
    if platform["platform"] != "Camera-ffmpeg" || platform["localhttp"] != true {
        return Err("unexpected Ufanet camera platform".into());
    }
    let cameras = platform["cameras"].as_array().ok_or("missing cameras")?;
    let mut existing = BTreeSet::new();
    for camera in cameras {
        let reference = camera["serialNumber"]
            .as_str()
            .filter(|reference| refs.contains(*reference))
            .ok_or("unexpected configured camera reference")?;
        if !existing.insert(reference.to_owned()) || camera["doorbell"] != true {
            return Err("invalid Ufanet camera configuration".into());
        }
        let video = &camera["videoConfig"];
        if video["audio"] != true || video["vcodec"] != "copy" {
            return Err("expected the current H.264 copy and AAC audio setup".into());
        }
    }
    if &existing != refs {
        return Err("configured cameras differ from Ufanet inventory".into());
    }
    Ok(())
}

fn process(binary: &str) -> Command {
    let mut command = Command::new(binary);
    command
        .kill_on_drop(true)
        .process_group(0)
        .stdin(Stdio::null());
    command
}

struct Service {
    label: &'static str,
    child: Child,
    group: Pid,
}

impl Service {
    fn launch(label: &'static str, command: &mut Command) -> Result<Self, Error> {
        let child = command.spawn()?;
        let group = Pid::from_raw(child.id().ok_or("child process ID not available")? as i32);
        Ok(Self {
            label,
            child,
            group,
        })
    }

    async fn ready_line(&mut self, wait: Duration, prefix: &str) -> Result<String, Error> {
        let out = self
            .child
            .stdout
            .take()
            .ok_or("missing service readiness output")?;
        let mut source = BufReader::new(out).lines();
        let line = timeout(wait, async {
            while let Some(line) = source.next_line().await? {
                if line.starts_with(prefix) {
                    return Ok::<_, Error>(line);
                }
                println!("{line}");
            }
            Err("service stopped before readiness".into())
        })
        .await??;
        tokio::spawn(async move {
            while let Ok(Some(line)) = source.next_line().await {
                println!("{line}");
            }
        });
        Ok(line)
    }

    async fn stop(&mut self) {
        let _ = killpg(self.group, Signal::SIGTERM);
        if timeout(Duration::from_secs(6), self.child.wait())
            .await
            .is_err()
        {
            let _ = killpg(self.group, Signal::SIGKILL);
            let _ = self.child.wait().await;
        }
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        // Terminates remaining members if the direct child failed before cleanup.
        let _ = killpg(self.group, Signal::SIGKILL);
    }
}

async fn inventory() -> Result<Cameras, Error> {
    let result = timeout(
        Duration::from_secs(22),
        process(MEDIA).args(["camera-map", STATE]).output(),
    )
    .await??;
    if !result.status.success() {
        return Err("Rust Ufanet camera inventory failed".into());
    }
    Ok(serde_json::from_slice(&result.stdout)?)
}

async fn check_port(
    service: &mut Service,
    address: SocketAddr,
    expected: &[u8; 3],
) -> Result<(), Error> {
    for _ in 0..35 {
        if service.child.try_wait()?.is_some() {
            return Err(format!("{} exited before serving", service.label).into());
        }
        if let Ok(Ok(true)) = timeout(Duration::from_millis(450), async {
            let mut stream = TcpStream::connect(address).await?;
            stream
                .write_all(b"GET /accessories HTTP/1.1\r\nHost: home\r\nConnection: close\r\n\r\n")
                .await?;
            let mut prefix = [0; 12];
            stream.read_exact(&mut prefix).await?;
            Ok::<_, std::io::Error>(&prefix[9..12] == expected)
        })
        .await
        {
            return Ok(());
        }
        sleep(Duration::from_millis(250)).await;
    }
    Err(format!("{} was not ready", service.label).into())
}

async fn check_jpeg(relay: u16, reference: &str) -> Result<(), Error> {
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, relay)).await?;
    let request = format!(
        "GET /camera/{reference}/snapshot.jpg HTTP/1.0\r\nHost: 127.0.0.1:{relay}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).await?;
    let mut response = Vec::new();
    stream
        .take(2 * 1024 * 1024 + 1)
        .read_to_end(&mut response)
        .await?;
    let Some(split) = response.windows(4).position(|bytes| bytes == b"\r\n\r\n") else {
        return Err("missing JPEG response headers".into());
    };
    let (header, body) = response.split_at(split + 4);
    if header.get(9..12) != Some(b"200")
        || !body.starts_with(b"\xff\xd8\xff")
        || !body.ends_with(b"\xff\xd9")
    {
        return Err("invalid JPEG response".into());
    }
    Ok(())
}

async fn verify_video(ffmpeg: PathBuf, relay: u16, refs: BTreeSet<String>) {
    for reference in refs {
        let jpeg = timeout(Duration::from_secs(16), check_jpeg(relay, &reference))
            .await
            .is_ok_and(|result| result.is_ok());
        let result = if jpeg { "validated" } else { "failed" };
        println!("Rust Ufanet video check {reference} JPEG: {result}");
        let url = format!("http://127.0.0.1:{relay}/camera/{reference}/live.m3u8");
        let hls = timeout(
            Duration::from_secs(20),
            process(ffmpeg.to_str().expect("validated FFmpeg path"))
                .args([
                    "-loglevel",
                    "error",
                    "-nostdin",
                    "-threads",
                    "1",
                    "-i",
                    &url,
                    "-map",
                    "0:v:0",
                    "-frames:v",
                    "1",
                    "-an",
                    "-f",
                    "null",
                    "-",
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status(),
        )
        .await
        .is_ok_and(|result| result.is_ok_and(|status| status.success()));
        let result = if hls { "decoded" } else { "failed" };
        println!("Rust Ufanet video check {reference} HLS: {result}");
    }
}

async fn start_receiver(
    mut command: Command,
    bind: Ipv4Addr,
    refs: &BTreeSet<String>,
) -> Result<(Service, String, u16), Error> {
    command
        .arg(bind.to_string())
        .args(refs)
        .stdout(Stdio::piped());
    let mut receiver = Service::launch("talkback receiver", &mut command)?;
    let line = receiver
        .ready_line(Duration::from_secs(27), "Ufanet microphone ")
        .await?;
    let (reference, port) = line
        .strip_prefix("Ufanet microphone ")
        .unwrap_or_default()
        .split_once(' ')
        .ok_or("invalid talkback readiness")?;
    let port = port.parse::<u16>()?;
    if !refs.contains(reference) || port == 0 {
        return Err("invalid talkback microphone endpoint".into());
    }
    Ok((receiver, reference.to_owned(), port))
}

async fn microphone(
    bind: Ipv4Addr,
    refs: &BTreeSet<String>,
    relay_port: u16,
) -> Result<(Service, String, u16), Error> {
    let mut command = process(FCM);
    command
        .arg("run")
        .env("UFANET_DOORBELL_RELAY_PORT", relay_port.to_string());
    start_receiver(command, bind, refs).await
}

async fn start(
    services: &mut Vec<Service>,
    bind: Ipv4Addr,
    ffmpeg: &Path,
    refs: &BTreeSet<String>,
    cameras: &Cameras,
    use_talkback: bool,
) -> Result<(), Error> {
    let ring = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?
        .local_addr()?
        .port();
    let mut relay = process(MEDIA);
    relay.args([STATE, "0"]).args(refs).env(
        "UFANET_RUST_RING",
        json!({"port":ring,"cameras":cameras}).to_string(),
    );
    relay.stdout(Stdio::piped());
    let mut media = Service::launch("media", &mut relay)?;
    let line = media
        .ready_line(Duration::from_secs(5), "http://127.0.0.1:")
        .await?;
    let relay_port = line
        .strip_prefix("http://127.0.0.1:")
        .ok_or("invalid Rust media relay origin")?
        .parse::<u16>()
        .ok()
        .filter(|port| *port != 0)
        .ok_or("invalid Rust relay port")?;
    services.push(media);
    println!("Rust Ufanet media and doorbell polling ready");

    let dir = PathBuf::from(RUNTIME).join("data");
    let profile = PathBuf::from(STATE).join("go-locks/layout.json");
    let mut locks = Service::launch(
        "locks",
        process("/ufanet/ufanet-locks")
            .arg("serve")
            .arg(profile)
            .arg(dir.join("persist"))
            .arg(bind.to_string()),
    )?;
    check_port(&mut locks, (bind, 51869).into(), b"401").await?;
    services.push(locks);
    println!("Rust Ufanet locks ready");

    let mic = if use_talkback {
        let (receiver, reference, port) = microphone(bind, refs, relay_port).await?;
        services.push(receiver);
        Some((reference, port))
    } else {
        None
    };

    let microphone = mic.map_or_else(
        || "0".into(),
        |(reference, port)| format!("{reference}:{port}"),
    );
    let mut command = process(CAMERA);
    command
        .arg("serve")
        .arg(Path::new(STATE).join("camera-layout.json"))
        .arg(dir.join("persist"))
        .arg(bind.to_string())
        .arg("51868")
        .arg(relay_port.to_string())
        .arg(ring.to_string())
        .arg(ffmpeg)
        .arg(microphone);
    let mut camera = Service::launch("Rust camera HomeKit", &mut command)?;
    check_port(&mut camera, (bind, 51868).into(), b"401").await?;
    services.push(camera);
    println!("Rust Ufanet camera HAP ready");
    println!("Rust Ufanet supervisor: both HomeKit bridges ready");
    if env::var("UFANET_SUPERVISOR_VERIFY_VIDEO").as_deref() == Ok("1") {
        tokio::spawn(verify_video(ffmpeg.to_owned(), relay_port, refs.clone()));
    }
    Ok(())
}

async fn run() -> Result<(), Error> {
    let args: Vec<_> = env::args().skip(1).collect();
    let [mode, bind, ffmpeg, talkback] = args.as_slice() else {
        return Err("usage: ufanet-supervisor {check|run} LAN_IP FFMPEG {talkback|mute}".into());
    };
    let bind = bind.parse::<Ipv4Addr>()?;
    let ffmpeg = Path::new(ffmpeg);
    if !bind.is_private()
        || !matches!(talkback.as_str(), "talkback" | "mute")
        || !matches!(mode.as_str(), "check" | "run")
        || !matches!(
            ffmpeg.to_str(),
            Some("/ufanet/ffmpeg-homebridge/ffmpeg" | "/usr/bin/ffmpeg")
        )
    {
        return Err("unsupported Ufanet deployment settings".into());
    }
    let config_path = PathBuf::from(RUNTIME).join("data/config.json");
    let config: Value = serde_json::from_reader(File::open(&config_path)?)?;
    let cameras = inventory().await?;
    let refs = prefs(Path::new(STATE), &cameras)?;
    let probe = talkback == "talkback";
    validate_cameras(&config, &refs)?;
    if mode == "check" {
        if probe && env::var("UFANET_CHECK_FCM").as_deref() == Ok("1") {
            let result = timeout(
                Duration::from_secs(11),
                process(FCM)
                    .arg("check")
                    .arg(bind.to_string())
                    .args(&refs)
                    .status(),
            )
            .await??;
            if !result.success() {
                return Err("Rust FCM profile check failed".into());
            }
        }
        println!(
            "Rust Ufanet supervisor verified existing camera identities and two lock references"
        );
        return Ok(());
    }
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(PathBuf::from(RUNTIME).join("bridge.lock"))?;
    lock.try_lock()?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut services = Vec::new();
    let result = tokio::select! {
        _ = terminate.recv() => Ok(()),
        _ = interrupt.recv() => Ok(()),
        result = start(&mut services, bind, ffmpeg, &refs, &cameras, probe) => {
            match result {
                Ok(()) => tokio::select! {
                    _ = terminate.recv() => Ok(()),
                    _ = interrupt.recv() => Ok(()),
                    result = async {
                        loop {
                            for service in &mut services {
                                if let Some(status) = service.child.try_wait()? {
                                    return Err(format!("{} stopped ({status})", service.label).into());
                                }
                            }
                            sleep(Duration::from_secs(1)).await;
                        }
                    } => result,
                },
                Err(error) => Err(error),
            }
        }
    };
    for mut service in services.into_iter().rev() {
        service.stop().await;
    }
    result
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Error> {
    run().await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn validates_the_existing_camera_references_and_video_settings() {
        let mut config = json!({
            "bridge":{"port":51868,"username":"02:00:00:00:00:01","pin":"111-22-333"},
            "platforms":[{"platform":"Camera-ffmpeg","localhttp":true,"cameras":[
               {"name":"Existing first camera","serialNumber":"abcdef123456","doorbell":true,"videoConfig":{"audio":true,"vcodec":"copy","maxFPS":25}},
               {"name":"Existing second camera","serialNumber":"fedcba654321","doorbell":true,"videoConfig":{"audio":true,"vcodec":"copy","returnAudioTarget":"old"}}
            ]}],"other":45
        });
        let refs = BTreeSet::from(["abcdef123456".into(), "fedcba654321".into()]);
        validate_cameras(&config, &refs).unwrap();
        config["platforms"][0]["cameras"][1]["videoConfig"]["vcodec"] = json!("unexpected");
        assert!(validate_cameras(&config, &refs).is_err());
    }
}
