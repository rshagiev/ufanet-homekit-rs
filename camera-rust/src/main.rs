#[path = "../../locks-rust/src/announce.rs"]
mod announce;
mod graph;
#[path = "../../locks-rust/src/legacy.rs"]
mod legacy;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use futures::FutureExt;
use graph::{Accessory, AccessorySpec};
use hap::{
    Config, HapType,
    accessory::AccessoryCategory,
    characteristic::Format,
    server::{IpServer, Server},
};
use hyper::{Body, Method, Request, Response, StatusCode, server::conn::Http, service::service_fn};
use legacy::{Identity, LegacyStorage};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    convert::Infallible,
    env,
    fs::File,
    io::{ErrorKind, Write},
    net::{IpAddr, Ipv4Addr},
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::{
    net::TcpListener,
    signal::unix::{SignalKind, signal},
};
use ufanet_camera::{media::CameraSource, snapshot::Snapshots, stream::CameraStream};

pub type Error = Box<dyn std::error::Error + Send + Sync>;
const HAP_PORT: u16 = 51868;

#[derive(Deserialize)]
struct Layout {
    username: String,
    port: u16,
    configuration: u64,
    graph_sha1: String,
    cameras: BTreeMap<u64, Camera>,
    accessories: Vec<AccessorySpec>,
}

#[derive(Clone, Deserialize)]
struct Camera {
    #[serde(rename = "ref")]
    reference: String,
    microphone: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Published {
    config_version: u64,
    config_hash: String,
    display_name: String,
    model: Option<String>,
}

struct Bridge {
    published: Published,
    identity: Identity,
    storage: LegacyStorage,
    device_id: hap::MacAddress,
    accessories: Vec<Accessory<Camera>>,
}

impl Layout {
    fn load(path: &str) -> Result<Self, Error> {
        Ok(serde_json::from_reader(File::open(path)?)?)
    }

    fn open(self, persist: &Path) -> Result<Bridge, Error> {
        if self.port != HAP_PORT
            || !(1..=65_535).contains(&self.configuration)
            || self.graph_sha1.len() != 40
            || !self.graph_sha1.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err("invalid exported camera bridge metadata".into());
        }
        let device_id: hap::MacAddress = self.username.parse()?;
        let identity_file = persist.join(format!(
            "AccessoryInfo.{}.json",
            device_id
                .to_hex_string()
                .replace(':', "")
                .to_ascii_uppercase(),
        ));
        let published: Published = serde_json::from_reader(File::open(&identity_file)?)?;
        if published.config_hash != self.graph_sha1
            || published.config_version != self.configuration
        {
            return Err("published camera graph changed since export".into());
        }
        if self.accessories.len() != 3
            || self.cameras.len() != 2
            || self.cameras.contains_key(&1)
            || self
                .cameras
                .values()
                .filter(|camera| camera.microphone)
                .count()
                > 1
        {
            return Err("expected camera bridge and two cameras".into());
        }
        let mut ids = HashSet::new();
        let mut references = HashSet::new();
        let mut accessories = Vec::new();
        for spec in self.accessories {
            let role = self.cameras.get(&spec.aid).cloned();
            if spec.aid == 0 || !ids.insert(spec.aid) || (spec.aid == 1) != role.is_none() {
                return Err("invalid camera accessory ID".into());
            }
            let mut actual: Vec<_> = spec
                .services
                .iter()
                .map(|service| service.kind.as_str())
                .collect();
            actual.sort_unstable();
            let expected: &[&str] = match &role {
                Some(camera) if camera.microphone => &["110", "112", "113", "121", "3E"],
                Some(_) => &["110", "112", "121", "3E"],
                None => &["3E", "A2"],
            };
            if actual != expected {
                return Err("camera services differ from the exported layout".into());
            }
            if let Some(camera) = &role {
                CameraSource::new(1, &camera.reference, None)?;
                if !references.insert(camera.reference.clone()) {
                    return Err("duplicate camera reference".into());
                }
            }
            accessories.push(spec.build(role, &mut BTreeMap::new())?);
        }
        let (identity, storage) = LegacyStorage::open(identity_file, ids.into_iter().collect())?;
        Ok(Bridge {
            published,
            identity,
            storage,
            device_id,
            accessories,
        })
    }
}

fn status(value: u8) -> Value {
    json!(STANDARD.encode([1, 1, value]))
}

fn tlv_error() -> hap::Error {
    hap::Error::InvalidValue(Format::Tlv8)
}

async fn bind(
    accessory: &mut Accessory<Camera>,
    stream: &Arc<CameraStream>,
    active_file: Option<PathBuf>,
) -> Result<(u64, u64), Error> {
    let mut status_iid = None;
    let mut bell_iid = None;
    for service in &mut accessory.services {
        for ch in &mut service.characteristics {
            match (service.kind, ch.get_type()) {
                (HapType::CameraStreamManagement, HapType::SetupEndpoint) => {
                    let view = stream.clone();
                    ch.on_read_async(Some(move || {
                        let view = view.clone();
                        async move { Ok(Some(json!(view.reply().await))) }.boxed()
                    }));
                    let stream = stream.clone();
                    ch.on_update_async(Some(move |_, value: Value| {
                        let stream = stream.clone();
                        async move {
                            stream
                                .prepare(value.as_str().ok_or_else(tlv_error)?)
                                .await
                                .map_err(|error| -> Error {
                                    eprintln!("Ufanet camera Setup Endpoints rejected: {error}");
                                    tlv_error().into()
                                })
                        }
                        .boxed()
                    }));
                }
                (HapType::CameraStreamManagement, HapType::SelectedStreamConfiguration) => {
                    let view = stream.clone();
                    ch.on_read_async(Some(move || {
                        let view = view.clone();
                        async move { Ok(Some(json!(view.selected().await))) }.boxed()
                    }));
                    let stream = stream.clone();
                    ch.on_update_async(Some(move |_, value: Value| {
                        let stream = stream.clone();
                        async move {
                            stream
                                .select(value.as_str().ok_or_else(tlv_error)?)
                                .await
                                .map_err(|error| -> Error {
                                    eprintln!("Ufanet camera Selected Stream rejected: {error}");
                                    tlv_error().into()
                                })
                        }
                        .boxed()
                    }));
                }
                (HapType::CameraStreamManagement, HapType::StreamingStatus) => {
                    status_iid = Some(ch.get_id());
                    let view = stream.clone();
                    ch.on_read_async(Some(move || {
                        let view = view.clone();
                        async move { Ok(Some(status(view.streaming_status()))) }.boxed()
                    }));
                }
                (HapType::CameraStreamManagement, HapType::Active) => {
                    let view = stream.clone();
                    ch.on_read_async(Some(move || {
                        let view = view.clone();
                        async move { Ok(Some(json!(u8::from(view.enabled().await)))) }.boxed()
                    }));
                    let stream = stream.clone();
                    let active_file = active_file.clone();
                    ch.on_update_async(Some(move |_, value: Value| {
                        let stream = stream.clone();
                        let active_file = active_file.clone();
                        async move {
                            let enabled = match value.as_u64() {
                                Some(0) => false,
                                Some(1) => true,
                                _ => return Err(hap::Error::InvalidValue(Format::UInt8).into()),
                            };
                            if let Some(path) = active_file {
                                write_enabled(&path, enabled)?;
                            }
                            stream.set_enabled(enabled).await;
                            Ok(())
                        }
                        .boxed()
                    }));
                }
                (HapType::Doorbell, HapType::ProgrammableSwitchEvent) => {
                    bell_iid = Some(ch.get_id())
                }
                _ => (),
            }
        }
    }
    Ok((
        status_iid.ok_or("missing streaming status")?,
        bell_iid.ok_or("missing doorbell event")?,
    ))
}

fn write_enabled(path: &Path, enabled: bool) -> Result<(), Error> {
    let dir = path.parent().ok_or("missing camera settings directory")?;
    let mut pending = tempfile::NamedTempFile::new_in(dir)?;
    pending.write_all(if enabled { b"1" } else { b"0" })?;
    pending.persist(path)?;
    Ok(())
}

async fn initial_enabled(
    accessory: &mut Accessory<Camera>,
    file: Option<&Path>,
) -> Result<bool, Error> {
    if let Some(path) = file {
        match std::fs::read_to_string(path) {
            Ok(value) if value == "1" => return Ok(true),
            Ok(value) if value == "0" => return Ok(false),
            Err(error) if error.kind() == ErrorKind::NotFound => (),
            _ => return Err("invalid stored camera setting".into()),
        }
    }
    let active = accessory
        .services
        .iter_mut()
        .find(|service| service.kind == HapType::CameraStreamManagement)
        .and_then(|service| {
            service
                .characteristics
                .iter_mut()
                .find(|c| c.get_type() == HapType::Active)
        })
        .ok_or("camera layout has no streaming toggle")?;
    match active.get_value().await? {
        Value::Bool(enabled) => Ok(enabled),
        value => value
            .as_u64()
            .filter(|value| *value <= 1)
            .map(|value| value != 0)
            .ok_or_else(|| "invalid exported camera setting".into()),
    }
}

type BellRoutes = BTreeMap<String, (u64, u64)>;

async fn doorbells(
    listener: TcpListener,
    server: IpServer,
    routes: BellRoutes,
) -> Result<(), Error> {
    let routes = Arc::new(routes);
    loop {
        let (stream, _) = listener.accept().await?;
        let server = server.clone();
        let routes = routes.clone();
        tokio::spawn(async move {
            let _ = Http::new()
                .http1_only(true)
                .http1_keep_alive(false)
                .serve_connection(
                    stream,
                    service_fn(move |request| {
                        let (server, routes) = (server.clone(), routes.clone());
                        async move { bell_request(request, &server, &routes).await }
                    }),
                )
                .await;
        });
    }
}

async fn bell_request(
    request: Request<Body>,
    server: &IpServer,
    routes: &BellRoutes,
) -> Result<Response<Body>, Infallible> {
    let target = request
        .uri()
        .query()
        .and_then(|raw| percent_encoding::percent_decode_str(raw).decode_utf8().ok());
    let event = if request.method() == Method::GET && request.uri().path() == "/doorbell" {
        target.as_deref().and_then(|name| routes.get(name)).copied()
    } else {
        None
    };
    let mut response = Response::new(Body::from(if let Some((aid, iid)) = event {
        server.notify_characteristic(aid, iid, json!(0)).await;
        "{\"error\":false}"
    } else {
        "{\"error\":true}"
    }));
    if event.is_none() {
        *response.status_mut() = StatusCode::NOT_FOUND;
    }
    response.headers_mut().insert(
        "Content-Type",
        hyper::header::HeaderValue::from_static("application/json"),
    );
    Ok(response)
}

struct Options<'a> {
    host: Ipv4Addr,
    port: u16,
    relay: u16,
    bell: u16,
    ffmpeg: &'a Path,
    persist: &'a Path,
    mic: Option<(&'a str, u16)>,
    fixture: bool,
}

async fn serve(bridge: Bridge, options: Options<'_>) -> Result<(), Error> {
    if options.fixture {
        if !options.host.is_loopback()
            || options.port == HAP_PORT
            || bridge.identity.setup != "PLT1"
        {
            return Err("camera fixture requires a synthetic pairing on loopback".into());
        }
    } else if !options.host.is_private() || options.port != HAP_PORT {
        return Err("camera bridge requires a private LAN address".into());
    }
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, options.bell)).await?;
    let config = Config {
        host: IpAddr::V4(options.host),
        port: options.port,
        name: bridge
            .published
            .model
            .unwrap_or_else(|| "homebridge".into()),
        device_id: bridge.device_id,
        device_ed25519_keypair: bridge.identity.keypair()?,
        configuration_number: bridge.published.config_version,
        category: AccessoryCategory::Bridge,
        protocol_version: "1.1".into(),
        external_mdns: true,
        ..Default::default()
    };
    let mut server = IpServer::new(config, bridge.storage).await?;
    let mut sources = BTreeMap::new();
    let mut streams = BTreeMap::new();
    let mut bells = BTreeMap::new();
    let mut statuses = Vec::new();
    for mut accessory in bridge.accessories {
        if let Some(camera) = &accessory.role {
            let aid = accessory.aid;
            let mic = if camera.microphone {
                let (reference, port) = options
                    .mic
                    .ok_or("camera layout requires its microphone relay")?;
                if reference != camera.reference {
                    return Err("microphone relay belongs to a different camera".into());
                }
                Some(port)
            } else {
                None
            };
            let photo = CameraSource::new(options.relay, &camera.reference, mic)?;
            let active_file = (!options.fixture)
                .then(|| options.persist.join(format!("UfanetCameraActive.{aid}")));
            let source = CameraSource::new(options.relay, &camera.reference, mic)?;
            let enabled = initial_enabled(&mut accessory, active_file.as_deref()).await?;
            let stream =
                CameraStream::new(source, PathBuf::from(options.ffmpeg), options.host, enabled);
            let (status_iid, bell_iid) = bind(&mut accessory, &stream, active_file).await?;
            let camera = accessory.role.as_ref().ok_or("camera role missing")?;
            bells.insert(
                format!(
                    "Домофон Уфанет {}",
                    camera.reference[8..].to_ascii_uppercase()
                ),
                (aid, bell_iid),
            );
            statuses.push((aid, status_iid, stream.subscribe()));
            sources.insert(aid, photo);
            streams.insert(aid, stream);
        }
        server.add_accessory(accessory).await?;
    }
    let photos = Arc::new(Snapshots::new(&sources));
    let streams = Arc::new(streams);
    server.set_resource_handler(Arc::new(move |request| {
        let (photos, streams) = (photos.clone(), streams.clone());
        async move {
            let specification: Value =
                serde_json::from_slice(&request).map_err(|_| hap::Error::Storage)?;
            let aid = specification["aid"].as_u64().ok_or(hap::Error::Storage)?;
            if !streams
                .get(&aid)
                .ok_or(hap::Error::Storage)?
                .enabled()
                .await
            {
                return Err(hap::Error::Storage);
            }
            tokio::task::spawn_blocking(move || photos.get(&request))
                .await
                .map_err(|_| hap::Error::Storage)?
                .map_err(|_| hap::Error::Storage)
        }
        .boxed()
    }));
    for (aid, iid, mut state) in statuses {
        let server = server.clone();
        tokio::spawn(async move {
            while state.changed().await.is_ok() {
                let value = *state.borrow_and_update();
                server.notify_characteristic(aid, iid, status(value)).await;
            }
        });
    }
    let advertisement = if options.fixture {
        None
    } else {
        let config = server.config_pointer();
        let config = config.lock().await;
        let instance = &bridge.published.display_name;
        let hostname = format!("{}.local.", instance.replace(' ', "-"));
        Some(announce::Announcement::publish_as(
            &config,
            &bridge.identity.setup,
            instance,
            &hostname,
        )?)
    };
    let mut terminate = signal(SignalKind::terminate())?;
    println!("Rust Ufanet camera bridge started");
    tokio::select! {
        result = server.run_handle() => result?,
        result = doorbells(listener, server.clone(), bells) => result?,
        _ = terminate.recv() => (),
    }
    drop(advertisement);
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Error> {
    let args: Vec<_> = env::args().skip(1).collect();
    if let [command, file, persist] = args.as_slice()
        && command == "check"
    {
        let bridge = Layout::load(file)?.open(Path::new(persist))?;
        println!(
            "Rust camera graph and existing pairings verified ({} accessories)",
            bridge.accessories.len()
        );
        return Ok(());
    }
    let [mode, file, persist, address, port, relay, bell, ffmpeg, mic] = args.as_slice() else {
        return Err("usage: ufanet-camera {serve|fixture} LAYOUT PERSIST IP HAP_PORT RELAY_PORT BELL_PORT FFMPEG {MIC_REF:PORT|0}".into());
    };
    if !matches!(mode.as_str(), "serve" | "fixture") {
        return Err("invalid camera bridge mode".into());
    }
    serve(
        Layout::load(file)?.open(Path::new(persist))?,
        Options {
            host: address.parse()?,
            port: port.parse()?,
            relay: relay.parse()?,
            bell: bell.parse()?,
            ffmpeg: Path::new(ffmpeg),
            persist: Path::new(persist),
            mic: if mic == "0" {
                None
            } else {
                let (reference, port) = mic.split_once(':').ok_or("invalid microphone relay")?;
                Some((reference, port.parse::<u16>()?))
            },
            fixture: mode == "fixture",
        },
    )
    .await
}
