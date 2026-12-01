mod ece;
mod mcs;
mod microphone;

use base64::Engine;
use p256::{SecretKey, pkcs8::DecodePrivateKey};
use serde::Deserialize;
use std::{
    collections::VecDeque,
    env,
    fs::{File, Permissions},
    net::Ipv4Addr,
    os::unix::fs::PermissionsExt,
    process::Stdio,
    time::Duration,
};
use tokio::{
    net::UdpSocket,
    process::Command,
    sync::mpsc,
    time::{sleep, timeout},
};

const STATE: &str = "/var/lib/ufanet";
const PROFILE: &str = "/var/lib/ufanet/talkback.json";
const MEDIA: &str = "/ufanet/ufanet-media";
type Error = Box<dyn std::error::Error + Send + Sync>;

#[derive(Deserialize)]
struct Profile {
    #[serde(rename = "ref")]
    reference: String,
    #[serde(default)]
    fcm_config: Config,
    credentials: Credentials,
}

#[derive(Deserialize)]
struct Config {
    #[serde(default = "chrome_default")]
    chrome_version: String,
}

fn chrome_default() -> String {
    "94.0.4606.51".into()
}

impl Default for Config {
    fn default() -> Self {
        Self {
            chrome_version: chrome_default(),
        }
    }
}

#[derive(Deserialize)]
struct Credentials {
    gcm: Device,
    keys: RawKeys,
}

#[derive(Deserialize)]
struct Device {
    android_id: String,
    security_token: String,
}

#[derive(Deserialize)]
struct RawKeys {
    private: String,
    secret: String,
}

fn protected(permissions: Permissions) -> bool {
    permissions.mode() & 0o077 == 0
}

impl Profile {
    fn load() -> Result<Self, Error> {
        let file = File::open(PROFILE)?;
        if !protected(file.metadata()?.permissions()) {
            return Err("talkback profile must be private".into());
        }
        serde_json::from_reader(file).map_err(|_| "invalid talkback profile".into())
    }

    fn keys(&self) -> Result<ece::Keys, Error> {
        let private = ece::BASE64.decode(&self.credentials.keys.private)?;
        let auth_secret = ece::BASE64
            .decode(&self.credentials.keys.secret)?
            .try_into()
            .map_err(|_| "invalid push authentication secret length")?;
        let private =
            SecretKey::from_pkcs8_der(&private).map_err(|_| "invalid push private key")?;
        Ok(ece::Keys {
            private,
            auth_secret,
        })
    }

    fn device_id(&self) -> Result<u64, Error> {
        let device = &self.credentials.gcm;
        let id = device
            .android_id
            .parse()
            .map_err(|_| "invalid registered device ID")?;
        if id == 0
            || !device
                .security_token
                .bytes()
                .all(|byte| byte.is_ascii_digit())
            || device.security_token.is_empty()
            || self.fcm_config.chrome_version.len() > 64
        {
            return Err("invalid registered push device".into());
        }
        Ok(id)
    }
}

async fn resolve_panel(reference: &str) -> Result<String, Error> {
    let lookup = Command::new(MEDIA)
        .args(["intercom-id", STATE, reference])
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = timeout(Duration::from_secs(9), lookup).await??;
    let panel = std::str::from_utf8(&output.stdout)?.trim();
    if !output.status.success()
        || panel.is_empty()
        || !panel.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err("configured talkback panel not found on the authorized account".into());
    }
    Ok(panel.to_owned())
}

async fn pushes(profile: Profile, device_id: u64, keys: ece::Keys, sender: mpsc::Sender<Vec<u8>>) {
    let mut seen = VecDeque::<String>::new();
    let mut backoff = Duration::from_secs(1);
    while !sender.is_closed() {
        let authenticated = timeout(
            Duration::from_secs(10),
            mcs::Connection::connect(
                device_id,
                &profile.credentials.gcm.security_token,
                &profile.fcm_config.chrome_version,
                seen.iter().cloned().collect(),
            ),
        )
        .await;
        if let Ok(Ok(mut connection)) = authenticated {
            println!("Ufanet talkback receiver ready (Rust FCM authenticated)");
            let since = tokio::time::Instant::now();
            while let Ok(push) = connection.next_push().await {
                let id = push
                    .persistent_id
                    .as_deref()
                    .filter(|value| !value.is_empty() && value.len() <= 256);
                let new = id.is_none_or(|id| seen.iter().all(|known| known != id));
                if new && push.payload.is_some() {
                    match keys.decrypt_push(&push) {
                        Ok(plain) => {
                            if sender.send(plain).await.is_err() {
                                return;
                            }
                        }
                        Err(_) => eprintln!("Ufanet Rust FCM rejected an encrypted payload"),
                    }
                }
                if let Some(id) = id {
                    if new {
                        seen.push_back(id.to_owned());
                        if seen.len() > 64 {
                            seen.pop_front();
                        }
                    }
                    if connection.ack(id).await.is_err() {
                        break;
                    }
                }
            }
            if since.elapsed() >= Duration::from_secs(30) {
                backoff = Duration::from_secs(1);
            }
        }
        eprintln!("Ufanet Rust FCM reconnecting");
        sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(20));
    }
}

async fn run() -> Result<(), Error> {
    let args: Vec<_> = env::args().skip(1).collect();
    let [mode, bind, refs @ ..] = args.as_slice() else {
        return Err("usage: ufanet-fcm {check|run} LAN_IP CAMERA_REF...".into());
    };
    let bind = bind.parse::<Ipv4Addr>()?;
    if !bind.is_private() || !matches!(mode.as_str(), "check" | "run") {
        return Err("unsupported Ufanet FCM arguments".into());
    }
    let profile = Profile::load()?;
    if !refs.contains(&profile.reference) {
        return Err("talkback profile does not match a configured camera".into());
    }
    let key = profile.keys()?;
    let id = profile.device_id()?;
    let panel = resolve_panel(&profile.reference).await?;
    if mode == "check" {
        println!("Ufanet Rust FCM verified the existing registration and authorized panel");
        return Ok(());
    }

    let relay = match env::var("UFANET_DOORBELL_RELAY_PORT") {
        Ok(port) => Some(port.parse::<std::num::NonZeroU16>()?.get()),
        Err(env::VarError::NotPresent) => None,
        Err(error) => return Err(error.into()),
    };
    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let (tx, rx) = mpsc::channel(4);
    let reference = profile.reference.clone();
    tokio::spawn(pushes(profile, id, key, tx));
    println!(
        "Ufanet microphone {reference} {}",
        socket.local_addr()?.port()
    );
    microphone::listen(socket, rx, panel, bind, &reference, relay).await
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    if let Err(error) = run().await {
        eprintln!("Ufanet Rust FCM receiver failed: {error}");
        std::process::exit(1);
    }
}
