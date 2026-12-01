mod calls;
mod provider;

use provider::{Catalog, Media, Provider};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::io;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tiny_http::{Header, Method, Request, Response, Server};

const CATALOG_TTL: Duration = Duration::from_secs(10);
const WORKERS: usize = 4;

struct Relay {
    provider: Provider,
    refs: HashSet<String>,
    host: String,
    catalog: Mutex<Option<(Instant, Catalog)>>,
    contract_only: bool,
    doorbell: Option<calls::Doorbell>,
}

impl Relay {
    fn source(&self, camera_ref: &str, media: Media) -> Result<String, provider::Error> {
        let mut cached = self.catalog.lock().expect("camera catalog poisoned");
        if let Some((expiry, catalog)) = cached.as_ref()
            && *expiry > Instant::now()
        {
            return catalog.source(camera_ref, media);
        }

        let catalog = if self.contract_only {
            self.provider.contract_catalog()?
        } else {
            self.provider.catalog()?
        };
        let source = catalog.source(camera_ref, media);
        *cached = Some((Instant::now() + CATALOG_TTL, catalog));
        source
    }

    fn handle(&self, request: Request) -> io::Result<()> {
        let matching_host = request
            .headers()
            .iter()
            .any(|header| header.field.equiv("Host") && header.value.as_str() == self.host);
        if matching_host
            && request.method() == &Method::Post
            && let Some((reference, timestamp)) = push_route(request.url())
            && self.refs.contains(reference)
            && let Some(doorbell) = &self.doorbell
        {
            let status = if doorbell.push(reference, timestamp) {
                204
            } else {
                503
            };
            return request.respond(Response::empty(status));
        }
        let Some((camera_ref, media)) = route(request.url()) else {
            return request.respond(Response::empty(404));
        };
        if request.method() != &Method::Get || !matching_host || !self.refs.contains(camera_ref) {
            return request.respond(Response::empty(404));
        }

        let url = match self.source(camera_ref, media) {
            Ok(url) => url,
            Err(error) => {
                eprintln!("Ufanet Rust media lookup: {error}");
                return request.respond(Response::empty(502));
            }
        };

        match media {
            Media::Live | Media::LiveMp4 => {
                let location = Header::from_bytes("Location", url).expect("encoded camera URL");
                request.respond(
                    Response::empty(302)
                        .with_header(location)
                        .with_header(no_store()),
                )
            }
            Media::Snapshot => match self.provider.jpeg(&url) {
                Ok(image) => request.respond(
                    Response::from_data(image)
                        .with_header(Header::from_bytes("Content-Type", "image/jpeg").unwrap())
                        .with_header(no_store()),
                ),
                Err(error) => {
                    eprintln!("Ufanet Rust media JPEG: {error}");
                    request.respond(Response::empty(502))
                }
            },
        }
    }
}

fn push_route(path: &str) -> Option<(&str, i64)> {
    let (reference, timestamp) = path.strip_prefix("/doorbell-push/")?.split_once('/')?;
    if !valid_ref(reference) {
        return None;
    }
    Some((reference, timestamp.parse().ok()?))
}

fn no_store() -> Header {
    Header::from_bytes("Cache-Control", "no-store").unwrap()
}

fn valid_ref(value: &str) -> bool {
    value.len() == 12
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn route(path: &str) -> Option<(&str, Media)> {
    let (camera_ref, path) = path.strip_prefix("/camera/")?.split_once('/')?;
    if !valid_ref(camera_ref) {
        return None;
    }
    match path {
        "snapshot.jpg" => Some((camera_ref, Media::Snapshot)),
        "live.m3u8" => Some((camera_ref, Media::Live)),
        "live.mp4" => Some((camera_ref, Media::LiveMp4)),
        _ => None,
    }
}

fn main() -> Result<(), Box<dyn Error + Send + Sync>> {
    let mut args = std::env::args().skip(1);
    let usage = "usage: ufanet-media SESSION_DIRECTORY PORT CAMERA_REF [CAMERA_REF ...]";
    let first = args.next().ok_or(usage)?;
    if first == "camera-map" {
        let usage = "usage: ufanet-media camera-map SESSION_DIRECTORY";
        let directory = PathBuf::from(args.next().ok_or(usage)?);
        if args.next().is_some() {
            return Err(usage.into());
        }
        println!(
            "{}",
            serde_json::to_string(&Provider::new(directory).camera_map()?)?
        );
        return Ok(());
    }
    if first == "intercom-id" {
        let usage = "usage: ufanet-media intercom-id SESSION_DIRECTORY CAMERA_REF";
        let directory = PathBuf::from(args.next().ok_or(usage)?);
        let reference = args.next().filter(|value| valid_ref(value)).ok_or(usage)?;
        if args.next().is_some() {
            return Err(usage.into());
        }
        println!("{}", Provider::new(directory).intercom_id(&reference)?);
        return Ok(());
    }
    if first == "open" {
        let usage = "usage: ufanet-media open SESSION_DIRECTORY INTERCOM_REF [--dry-run]";
        let directory = PathBuf::from(args.next().ok_or(usage)?);
        let door = args.next().filter(|door| valid_ref(door)).ok_or(usage)?;
        let dry_run = match args.next().as_deref() {
            None => false,
            Some("--dry-run") if args.next().is_none() => true,
            _ => return Err(usage.into()),
        };
        Provider::new(directory).open_door(&door, dry_run)?;
        return Ok(());
    }
    if first == "check-locks" {
        let usage = "usage: ufanet-media check-locks SESSION_DIRECTORY LOCK_LAYOUT";
        let directory = PathBuf::from(args.next().ok_or(usage)?);
        let layout = std::fs::File::open(args.next().ok_or(usage)?)?;
        let layout: LockLayout = serde_json::from_reader(layout)?;
        let refs: Vec<_> = layout.refs.into_values().collect();
        if args.next().is_some()
            || refs.len() != 2
            || refs[0] == refs[1]
            || refs.iter().any(|door| !valid_ref(door))
        {
            return Err("invalid Ufanet lock references".into());
        }
        Provider::new(directory).check_locks(&refs)?;
        println!("Ufanet Rust verified both intercom targets");
        return Ok(());
    }
    if first == "check-calls" {
        let usage = "usage: ufanet-media check-calls SESSION_DIRECTORY";
        let directory = PathBuf::from(args.next().ok_or(usage)?);
        if args.next().is_some() {
            return Err(usage.into());
        }
        Provider::new(directory).call_history()?;
        println!("Ufanet Rust call history readable");
        return Ok(());
    }
    let directory = PathBuf::from(first);
    let port: u16 = args.next().ok_or(usage)?.parse()?;
    let refs: HashSet<String> = args.collect();
    if refs.is_empty() || refs.iter().any(|camera_ref| !valid_ref(camera_ref)) {
        return Err(usage.into());
    }
    let ring = match std::env::var("UFANET_RUST_RING") {
        Ok(json) => Some(RingConfig::parse(&json, &refs)?),
        Err(std::env::VarError::NotPresent) => None,
        Err(error) => return Err(error.into()),
    };

    let server = Server::http(("127.0.0.1", port))?;
    let relay = Relay {
        provider: Provider::new(directory),
        refs,
        host: server.server_addr().to_string(),
        catalog: Mutex::new(None),
        contract_only: std::env::var("UFANET_MEDIA_CONTRACT_ONLY").is_ok_and(|value| value == "1"),
        doorbell: ring.map(|ring| {
            calls::Doorbell::new(ring.port, ring.cameras, time::OffsetDateTime::now_utc())
        }),
    };

    // The supervisor reads the first line to get the listening URL.
    println!("http://{}", relay.host);
    std::thread::scope(|scope| {
        if let Some(doorbell) = &relay.doorbell {
            scope.spawn(|| calls::watch(&relay.provider, doorbell));
        }
        for _ in 1..WORKERS {
            scope.spawn(|| serve(&server, &relay));
        }
        serve(&server, &relay);
    });
    Ok(())
}

#[derive(Deserialize)]
struct LockLayout {
    refs: HashMap<String, String>,
}

#[derive(Deserialize)]
struct RingConfig {
    port: u16,
    cameras: HashMap<String, String>,
}

impl RingConfig {
    fn parse(json: &str, refs: &HashSet<String>) -> Result<Self, Box<dyn Error + Send + Sync>> {
        let config: Self = serde_json::from_str(json)?;
        if config.port == 0
            || config.cameras.is_empty()
            || config
                .cameras
                .iter()
                .any(|(number, reference)| number.is_empty() || !refs.contains(reference))
        {
            return Err("invalid Ufanet Rust doorbell configuration".into());
        }
        Ok(config)
    }
}

fn serve(server: &Server, relay: &Relay) {
    for request in server.incoming_requests() {
        let _ = relay.handle(request);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_route_accepts_a_camera_reference_and_unix_timestamp() {
        assert_eq!(
            push_route("/doorbell-push/012345abcdef/1760000000000"),
            Some(("012345abcdef", 1760000000000))
        );
        assert!(push_route("/doorbell-push/012345ABCDEF/1760000000").is_none());
        assert!(push_route("/doorbell-push/012345abcdef/1760000000/extra").is_none());
    }

    #[test]
    fn accepts_exact_camera_paths() {
        assert!(matches!(
            route("/camera/012345abcdef/live.m3u8"),
            Some(("012345abcdef", Media::Live))
        ));
        assert!(matches!(
            route("/camera/012345abcdef/snapshot.jpg"),
            Some(("012345abcdef", Media::Snapshot))
        ));
        assert!(route("/camera/012345ABCDEF/live.m3u8").is_none());
        assert!(route("/camera/012345abcdef/live.m3u8?x=1").is_none());
        assert!(route("/camera/012345abcdef/live.m3u8/foo").is_none());
    }

    #[test]
    fn ring_config_accepts_only_references_served_by_the_local_relay() {
        let refs = HashSet::from(["012345abcdef".into()]);
        let config =
            RingConfig::parse(r#"{"port":45321,"cameras":{"42":"012345abcdef"}}"#, &refs).unwrap();
        assert_eq!(config.port, 45321);
        assert!(
            RingConfig::parse(r#"{"port":45321,"cameras":{"42":"aaaaaaaaaaaa"}}"#, &refs).is_err()
        );
        assert!(RingConfig::parse(r#"{"port":0,"cameras":{"42":"012345abcdef"}}"#, &refs).is_err());
    }
}
