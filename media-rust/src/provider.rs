use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fmt::{self, Display};
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const API_BASE: &str = "https://dom.ufanet.ru";
const MAX_BODY_BYTES: u64 = 2 * 1024 * 1024;
const VIDEO_TOKEN_TTL: u32 = 20_800;

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    Http(u16),
    Network(&'static str),
    Format(&'static str),
    Lookup(&'static str),
}

impl Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "session file: {error}"),
            Self::Http(code) => write!(f, "Ufanet HTTP {code}"),
            Self::Network(reason) => write!(f, "Ufanet request failed ({reason})"),
            Self::Format(reason) | Self::Lookup(reason) => f.write_str(reason),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

type Result<T> = std::result::Result<T, Error>;

#[derive(Deserialize, Serialize)]
struct Tokens {
    access: String,
    refresh: String,
}

impl Tokens {
    fn check(self) -> Result<Self> {
        if self.access.is_empty() || self.refresh.is_empty() {
            return Err(Error::Format("missing Ufanet tokens"));
        }
        Ok(self)
    }
}

#[derive(Deserialize)]
struct Claims {
    exp: u64,
}

fn token_expiry(token: &str) -> u64 {
    token
        .split('.')
        .nth(1)
        .and_then(|payload| URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')).ok())
        .and_then(|claims| serde_json::from_slice::<Claims>(&claims).ok())
        .map_or(0, |claims| claims.exp)
}

pub struct Catalog {
    devices: Vec<Value>,
    cameras: Vec<Value>,
    contract_cameras: Vec<Value>,
}

#[derive(Clone, Copy)]
pub enum Media {
    Snapshot,
    Live,
    LiveMp4,
}

enum JsonMethod {
    Get,
    PostEmpty,
    Post(Value),
}

pub fn identifier(value: &Value) -> Option<String> {
    match value {
        Value::String(value) if !value.is_empty() => Some(value.to_owned()),
        Value::Number(value) => Some(value.to_string()),
        _ => None,
    }
}

fn camera_numbers(devices: &[Value]) -> BTreeSet<String> {
    devices
        .iter()
        .filter_map(|device| identifier(&device["cctv_number"]))
        .collect()
}

fn reference(id: &str) -> String {
    Sha256::digest(id.as_bytes())[..6]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn provider_host(value: &Value) -> Result<String> {
    let host = value.as_str().unwrap_or_default().to_ascii_lowercase();
    let supported = ["ucams.ru", "ufanet.ru"].iter().any(|root| {
        host == *root
            || host
                .strip_suffix(root)
                .is_some_and(|part| part.ends_with('.'))
    });
    let valid = host.split('.').all(|label| {
        !label.is_empty()
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    });
    if supported && valid {
        Ok(host)
    } else {
        Err(Error::Format("unexpected camera host"))
    }
}

fn contract_provider(rows: &[Value]) -> Result<String> {
    let mut hosts = BTreeSet::new();
    for value in rows
        .iter()
        .filter_map(|row| row["isp_org"]["cams_server"]["url"].as_str())
        .filter(|value| !value.is_empty())
    {
        let uri = value
            .parse::<ureq::http::Uri>()
            .map_err(|_| Error::Format("invalid camera contract URL"))?;
        if !matches!(uri.scheme_str(), Some("https" | "http"))
            || uri
                .authority()
                .is_some_and(|authority| authority.as_str().contains('@'))
        {
            return Err(Error::Format("invalid camera contract URL"));
        }
        let host = uri
            .host()
            .ok_or(Error::Format("missing camera contract host"))?;
        hosts.insert(provider_host(&json!(host))?);
    }
    if hosts.len() != 1 {
        return Err(Error::Lookup(
            "camera contract host unavailable or ambiguous",
        ));
    }
    let host = hosts
        .pop_first()
        .ok_or(Error::Lookup("camera contract host unavailable"))?;
    Ok(format!("https://{host}"))
}

pub fn path_segment(value: &str) -> String {
    use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
    const UNRESERVED_EXCLUDED: &AsciiSet = &NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'_')
        .remove(b'.')
        .remove(b'~');
    utf8_percent_encode(value, UNRESERVED_EXCLUDED).to_string()
}

impl Catalog {
    pub fn source(&self, camera_ref: &str, media: Media) -> Result<String> {
        let mut ids = self.devices.iter().filter_map(|device| {
            let id = identifier(&device["id"])?;
            if reference(&id) != camera_ref {
                return None;
            }
            identifier(&device["cctv_number"])
        });
        let id = ids
            .next()
            .ok_or(Error::Lookup("camera reference not found"))?;
        if ids.next().is_some() {
            return Err(Error::Lookup("ambiguous camera reference"));
        }

        match camera_source(&self.cameras, &id, media)? {
            Some(url) => Ok(url),
            None => camera_source(&self.contract_cameras, &id, media)?
                .ok_or(Error::Lookup("camera source unavailable")),
        }
    }
}

fn camera_source(rows: &[Value], id: &str, media: Media) -> Result<Option<String>> {
    let mut matches = rows.iter().filter_map(|camera| {
        let token = camera["token_l"]
            .as_str()
            .filter(|token| !token.is_empty())?;
        (identifier(&camera["number"]).as_deref() == Some(id)).then_some((camera, token))
    });
    let Some((camera, token)) = matches.next() else {
        return Ok(None);
    };
    if matches.next().is_some() {
        return Err(Error::Lookup("ambiguous camera source"));
    }

    let number = path_segment(&id);
    let mut query = form_urlencoded::Serializer::new(String::new());
    query.append_pair("token", token);
    let (host_field, path) = match media {
        Media::Snapshot => (
            "screenshot_domain",
            format!("/api/v0/screenshots/{number}~600.jpg"),
        ),
        Media::Live => {
            query.append_pair("tracks", "v1a1");
            ("domain", format!("/{number}/index.m3u8"))
        }
        Media::LiveMp4 => {
            query.append_pair("tracks", "a1v1");
            query.append_pair("realtime", "true");
            ("domain", format!("/{number}/mse_ld"))
        }
    };
    let host = provider_host(&camera["servers"][host_field])
        .or_else(|_| provider_host(&camera["server"][host_field]));
    Ok(host
        .ok()
        .map(|host| format!("https://{host}{path}?{}", query.finish())))
}

pub struct Provider {
    directory: PathBuf,
    base: String,
    agent: ureq::Agent,
}

impl Provider {
    pub fn new(directory: PathBuf) -> Self {
        Self::configure(directory, API_BASE.to_owned(), true)
    }

    fn configure(directory: PathBuf, base: String, https_only: bool) -> Self {
        let agent = ureq::Agent::config_builder()
            .https_only(https_only)
            .proxy(None)
            .max_redirects(0)
            .timeout_global(Some(Duration::from_secs(8)))
            .build()
            .new_agent();
        Self {
            directory,
            base,
            agent,
        }
    }

    fn session(&self, rejected: Option<&str>) -> Result<String> {
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(self.directory.join("session.lock"))?;
        lock.lock()?;
        let path = self.directory.join("session.json");
        let saved: Tokens = serde_json::from_reader(File::open(&path)?)
            .map_err(|_| Error::Format("invalid session file"))?;
        let saved = saved.check()?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        if rejected != Some(saved.access.as_str()) && token_expiry(&saved.access) > now + 90 {
            return Ok(saved.access);
        }

        let body = json!({ "token": saved.refresh });
        let updated: Tokens = self.json("/api/v1/auth/refresh/", None, Some(body))?;
        let updated = updated.check()?;
        let mut staging = tempfile::NamedTempFile::new_in(&self.directory)?;
        serde_json::to_writer(&mut staging, &updated)
            .map_err(|_| Error::Format("cannot serialize session"))?;
        staging.flush()?;
        staging.as_file().sync_all()?;
        staging
            .persist(path)
            .map_err(|error| Error::Io(error.error))?;
        // Both implementations hold session.lock until the replacement is visible.
        File::open(&self.directory)?.sync_all()?;
        Ok(updated.access)
    }

    fn json<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        access: Option<&str>,
        body: Option<Value>,
    ) -> Result<T> {
        let url = format!("{}{path}", self.base);
        let authorization = access.map(|access| format!("JWT {access}"));
        self.request_json(
            &url,
            authorization.as_deref(),
            body.map_or(JsonMethod::Get, JsonMethod::Post),
        )
    }

    fn request_json<T: serde::de::DeserializeOwned>(
        &self,
        url: &str,
        authorization: Option<&str>,
        method: JsonMethod,
    ) -> Result<T> {
        let response = if matches!(method, JsonMethod::Get) {
            let mut request = self
                .agent
                .get(url)
                .header("User-Agent", "okhttp/4.9.0")
                .header("Accept", "application/json");
            if let Some(auth) = authorization {
                request = request.header("Authorization", auth);
            }
            request.call()
        } else {
            let mut request = self
                .agent
                .post(url)
                .header("User-Agent", "okhttp/4.9.0")
                .header("Accept", "application/json");
            if let Some(auth) = authorization {
                request = request.header("Authorization", auth);
            }
            match method {
                JsonMethod::Post(body) => request.send_json(body),
                JsonMethod::PostEmpty => request.send_empty(),
                JsonMethod::Get => unreachable!(),
            }
        };
        checked(response)?
            .body_mut()
            .with_config()
            .limit(MAX_BODY_BYTES)
            .read_json()
            .map_err(request_error)
    }

    pub fn catalog(&self) -> Result<Catalog> {
        self.authorized(|access| {
            let devices = self.intercoms(access)?;
            let primary = self
                .json("/api/v1/cctv/", Some(access), None)
                .and_then(result_list);
            let (cameras, primary_failure) = match primary {
                Ok(cameras) => (cameras, None),
                Err(Error::Http(401)) => return Err(Error::Http(401)),
                Err(error) => (Vec::new(), Some(error)),
            };
            let missing: Vec<_> = camera_numbers(&devices)
                .into_iter()
                .filter(|id| {
                    [Media::Snapshot, Media::Live]
                        .iter()
                        .any(|media| matches!(camera_source(&cameras, id, *media), Ok(None)))
                })
                .collect();
            let mut contract_cameras = Vec::new();
            if !missing.is_empty() {
                match self.contract_cameras(access, &missing) {
                    Ok(fallback) => contract_cameras = fallback,
                    Err(fallback_error) => {
                        if let Some(error) = primary_failure {
                            return Err(error);
                        }
                        eprintln!("Ufanet camera contract lookup failed: {fallback_error}");
                    }
                }
            }
            Ok(Catalog {
                devices,
                cameras,
                contract_cameras,
            })
        })
    }

    pub fn contract_catalog(&self) -> Result<Catalog> {
        self.authorized(|access| {
            let devices = self.intercoms(access)?;
            let numbers: Vec<_> = camera_numbers(&devices).into_iter().collect();
            if numbers.is_empty() {
                return Err(Error::Lookup("no cameras on the current profile"));
            }
            let contract_cameras = self.contract_cameras(access, &numbers)?;
            Ok(Catalog {
                devices,
                cameras: Vec::new(),
                contract_cameras,
            })
        })
    }

    fn contract_cameras(&self, access: &str, missing: &[String]) -> Result<Vec<Value>> {
        let contracts = self.json("/api/v0/contract/", Some(access), None)?;
        let base = contract_provider(&result_list(contracts)?)?;
        self.cameras_at_contract_provider(&base, access, missing)
    }

    fn cameras_at_contract_provider(
        &self,
        base: &str,
        access: &str,
        missing: &[String],
    ) -> Result<Vec<Value>> {
        let auth: Value = self.request_json(
            &format!("{base}/api/v0/auth/?ttl={VIDEO_TOKEN_TTL}"),
            Some(&format!("JWT {access}")),
            JsonMethod::PostEmpty,
        )?;
        let token = auth["token"]
            .as_str()
            .filter(|token| !token.is_empty())
            .ok_or(Error::Format("missing camera contract token"))?;
        let rows = self.request_json(
            &format!("{base}/api/v0/cameras/this/?lang=ru"),
            Some(&format!("Bearer {token}")),
            JsonMethod::Post(json!({
                "fields": ["number", "server", "token_l"],
                "numbers": missing,
                "token_l_ttl": VIDEO_TOKEN_TTL,
                "page": 1,
                "page_size": missing.len(),
            })),
        )?;
        result_list(rows)
    }

    pub fn call_history(&self) -> Result<Vec<Value>> {
        self.authorized(|access| {
            let rows = self.json(
                "/api/v1/skuds/call-history/?page=1&page_size=20",
                Some(access),
                None,
            )?;
            result_list(rows)
        })
    }

    pub fn camera_map(&self) -> Result<std::collections::BTreeMap<String, String>> {
        self.authorized(|access| {
            let mut cameras = std::collections::BTreeMap::new();
            for device in self.intercoms(access)? {
                let Some(number) = identifier(&device["cctv_number"]) else {
                    continue;
                };
                let id =
                    identifier(&device["id"]).ok_or(Error::Format("intercom without an ID"))?;
                if cameras.insert(number, reference(&id)).is_some() {
                    return Err(Error::Format("duplicate Ufanet camera number"));
                }
            }
            Ok(cameras)
        })
    }

    fn intercoms(&self, access: &str) -> Result<Vec<Value>> {
        result_list(self.json("/api/v0/skud/shared/", Some(access), None)?)
    }

    pub fn check_locks(&self, references: &[String]) -> Result<()> {
        self.authorized(|access| {
            let devices = self.intercoms(access)?;
            for reference in references {
                find_door(&devices, reference)?;
            }
            Ok(())
        })
    }

    pub fn intercom_id(&self, reference: &str) -> Result<String> {
        self.authorized(|access| find_door(&self.intercoms(access)?, reference))
    }

    pub fn open_door(&self, reference: &str, dry_run: bool) -> Result<()> {
        let (device, access) = self.authorized(|access| {
            let devices = self.intercoms(access)?;
            Ok((find_door(&devices, reference)?, access.to_owned()))
        })?;
        if dry_run {
            return Ok(());
        }

        // The command may already have reached the panel when a response fails.
        let reply: Value = self.json(
            &format!("/api/v0/skud/shared/{device}/open/?door=1"),
            Some(&access),
            None,
        )?;
        if reply["result"].as_bool() != Some(true) {
            return Err(Error::Format("Ufanet did not acknowledge the lock command"));
        }
        Ok(())
    }

    fn authorized<T>(&self, operation: impl Fn(&str) -> Result<T>) -> Result<T> {
        let access = self.session(None)?;
        match operation(&access) {
            Err(Error::Http(401)) => operation(&self.session(Some(&access))?),
            result => result,
        }
    }

    pub fn jpeg(&self, url: &str) -> Result<Vec<u8>> {
        let result = checked(
            self.agent
                .get(url)
                .header("User-Agent", "okhttp/4.9.0")
                .call(),
        )?
        .body_mut()
        .with_config()
        .limit(MAX_BODY_BYTES)
        .read_to_vec()
        .map_err(request_error)?;
        if !result.starts_with(&[0xff, 0xd8, 0xff]) {
            return Err(Error::Format("upstream response is not a JPEG"));
        }
        Ok(result)
    }
}

fn find_door(devices: &[Value], door_ref: &str) -> Result<String> {
    let mut matches = devices.iter().filter_map(|device| {
        let id = identifier(&device["id"])?;
        (reference(&id) == door_ref).then_some((device, id))
    });
    let (device, id) = matches
        .next()
        .ok_or(Error::Lookup("intercom reference not found"))?;
    if matches.next().is_some() {
        return Err(Error::Lookup("ambiguous intercom reference"));
    }
    if !id.bytes().all(|byte| byte.is_ascii_digit())
        || !matches!(&device["open_type"], Value::Null)
            && device["open_type"].as_str() != Some("http")
    {
        return Err(Error::Format("unsupported Ufanet intercom opening method"));
    }
    Ok(id)
}

fn result_list(response: Value) -> Result<Vec<Value>> {
    let entries = match response {
        Value::Array(entries) => Some(entries),
        Value::Object(mut fields) => match fields.remove("results") {
            Some(Value::Array(entries)) => Some(entries),
            _ => None,
        },
        _ => None,
    };
    entries
        .filter(|entries| entries.iter().all(Value::is_object))
        .ok_or(Error::Format("unexpected provider result list"))
}

fn request_error(error: ureq::Error) -> Error {
    match error {
        ureq::Error::StatusCode(status) => Error::Http(status),
        ureq::Error::Tls(_) | ureq::Error::Rustls(_) => Error::Network("TLS"),
        ureq::Error::HostNotFound => Error::Network("DNS"),
        ureq::Error::Timeout(_) => Error::Network("timeout"),
        ureq::Error::BodyExceedsLimit(_) => Error::Network("body too large"),
        ureq::Error::Json(_) => Error::Format("invalid provider JSON"),
        _ => Error::Network("transport"),
    }
}

fn checked(
    response: std::result::Result<ureq::http::Response<ureq::Body>, ureq::Error>,
) -> Result<ureq::http::Response<ureq::Body>> {
    let response = response.map_err(request_error)?;
    if !response.status().is_success() {
        return Err(Error::Http(response.status().as_u16()));
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn contract_candidates_are_restricted_to_a_single_provider() {
        let contract = |url| json!({"isp_org":{"cams_server":{"url":url}}});
        assert_eq!(
            contract_provider(&[
                contract("https://cams.ucams.ru/api"),
                contract("http://cams.ucams.ru")
            ])
            .unwrap(),
            "https://cams.ucams.ru"
        );
        assert!(
            contract_provider(&[
                contract("https://cams.ucams.ru"),
                contract("https://other.ufanet.ru")
            ])
            .is_err()
        );
        assert!(contract_provider(&[contract("https://ucams.ru.evil.example")]).is_err());
        assert!(contract_provider(&[contract("https://example.invalid@ucams.ru")]).is_err());
    }

    #[test]
    fn missing_primary_source_uses_the_contract_camera_with_scoped_credentials() {
        let directory = tempfile::tempdir().unwrap();
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let base = format!("http://{}", server.server_addr());
        let provider = Provider::configure(directory.path().into(), base.clone(), false);
        let authorization = |request: &tiny_http::Request| {
            request
                .headers()
                .iter()
                .find(|header| header.field.equiv("Authorization"))
                .map(|header| header.value.to_string())
        };
        let fallback = std::thread::scope(|scope| {
            scope.spawn(|| {
                let request = server
                    .recv_timeout(Duration::from_secs(3))
                    .unwrap()
                    .unwrap();
                assert_eq!(request.method(), &tiny_http::Method::Post);
                assert_eq!(request.url(), "/api/v0/auth/?ttl=20800");
                assert_eq!(
                    authorization(&request).as_deref(),
                    Some("JWT fixture-session")
                );
                request
                    .respond(tiny_http::Response::from_string(
                        r#"{"token":"fixture-video"}"#,
                    ))
                    .unwrap();
                let mut request = server
                    .recv_timeout(Duration::from_secs(3))
                    .unwrap()
                    .unwrap();
                assert_eq!(request.method(), &tiny_http::Method::Post);
                assert_eq!(request.url(), "/api/v0/cameras/this/?lang=ru");
                assert_eq!(
                    authorization(&request).as_deref(),
                    Some("Bearer fixture-video")
                );
                let body: Value = serde_json::from_reader(request.as_reader()).unwrap();
                assert_eq!(body["numbers"], json!(["7"]));
                assert_eq!(body["token_l_ttl"], 20_800);
                request
                    .respond(tiny_http::Response::from_string(
                        r#"[{
                    "number":7,"token_l":"fallback",
                    "server":{"domain":"cams.ucams.ru","screenshot_domain":"jpeg.ucams.ru"}
                }]"#,
                    ))
                    .unwrap();
            });
            provider
                .cameras_at_contract_provider(&base, "fixture-session", &["7".into()])
                .unwrap()
        });
        let catalog = Catalog {
            devices: vec![json!({"id":123,"cctv_number":7})],
            cameras: vec![
                json!({"number":7,"token_l":"primary","servers":{"domain":"cams.ufanet.ru"}}),
            ],
            contract_cameras: fallback,
        };
        let camera_ref = reference("123");
        assert_eq!(
            catalog.source(&camera_ref, Media::Live).unwrap(),
            "https://cams.ufanet.ru/7/index.m3u8?token=primary&tracks=v1a1"
        );
        assert_eq!(
            catalog.source(&camera_ref, Media::LiveMp4).unwrap(),
            "https://cams.ufanet.ru/7/mse_ld?token=primary&tracks=a1v1&realtime=true"
        );
        assert_eq!(
            catalog.source(&camera_ref, Media::Snapshot).unwrap(),
            "https://jpeg.ucams.ru/api/v0/screenshots/7~600.jpg?token=fallback"
        );
    }

    #[test]
    fn lock_validation_is_read_only_and_open_is_not_replayed_on_401() {
        let directory = tempfile::tempdir().unwrap();
        let access = format!("a.{}.b", URL_SAFE_NO_PAD.encode(br#"{"exp":4102444800}"#));
        fs::write(
            directory.path().join("session.json"),
            json!({"access":access,"refresh":"test-refresh"}).to_string(),
        )
        .unwrap();
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let provider = Provider::configure(
            directory.path().into(),
            format!("http://{}", server.server_addr()),
            false,
        );
        let first = reference("123");
        let second = reference("456");
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let devices = json!([{"id":123,"open_type":"http"},{"id":"456"}]).to_string();
                for _ in 0..3 {
                    let request = server
                        .recv_timeout(Duration::from_secs(3))
                        .unwrap()
                        .unwrap();
                    assert_eq!(request.url(), "/api/v0/skud/shared/");
                    request
                        .respond(tiny_http::Response::from_string(devices.clone()))
                        .unwrap();
                }
                let request = server
                    .recv_timeout(Duration::from_secs(3))
                    .unwrap()
                    .unwrap();
                assert_eq!(request.url(), "/api/v0/skud/shared/123/open/?door=1");
                request.respond(tiny_http::Response::empty(401)).unwrap();
                assert!(
                    server
                        .recv_timeout(Duration::from_millis(150))
                        .unwrap()
                        .is_none()
                );
            });
            provider.check_locks(&[first.clone(), second]).unwrap();
            provider.open_door(&first, true).unwrap();
            assert!(matches!(
                provider.open_door(&first, false),
                Err(Error::Http(401))
            ));
        });
    }

    #[test]
    fn rejects_duplicate_and_non_http_lock_targets() {
        let duplicate = json!([{"id":123},{"id":"123"}]);
        let sip = json!([{"id":123,"open_type":"sip"}]);
        let malformed = json!([{"id":"123/456"}]);
        assert!(find_door(duplicate.as_array().unwrap(), &reference("123")).is_err());
        assert!(find_door(sip.as_array().unwrap(), &reference("123")).is_err());
        assert!(find_door(malformed.as_array().unwrap(), &reference("123/456")).is_err());
    }

    #[test]
    fn resolves_the_correct_camera_and_encodes_provider_fields() {
        let catalog = Catalog {
            devices: vec![
                json!({"id": 123, "cctv_number": "A /7"}),
                json!({"id": 456, "cctv_number": 10}),
            ],
            cameras: vec![
                json!({"number": 10, "token_l": "other"}),
                json!({"number": "A /7", "token_l": "a+/&==", "servers": {
                    "domain": "HLS.ucams.ru", "screenshot_domain": "jpg.ufanet.ru"
                }}),
            ],
            contract_cameras: Vec::new(),
        };
        let reference = reference("123");
        assert_eq!(
            catalog.source(&reference, Media::Live).unwrap(),
            "https://hls.ucams.ru/A%20%2F7/index.m3u8?token=a%2B%2F%26%3D%3D&tracks=v1a1"
        );
        assert_eq!(
            catalog.source(&reference, Media::Snapshot).unwrap(),
            "https://jpg.ufanet.ru/api/v0/screenshots/A%20%2F7~600.jpg?token=a%2B%2F%26%3D%3D"
        );
        assert!(provider_host(&json!("ufanet.ru.other.example")).is_err());
        assert!(provider_host(&json!("a..ufanet.ru")).is_err());
    }

    #[test]
    fn unauthorized_catalog_refreshes_session_once() {
        let temp = tempfile::tempdir().unwrap();
        let old = format!("a.{}.b", URL_SAFE_NO_PAD.encode(br#"{"exp":4102444800}"#));
        let new = format!("x.{}.y", URL_SAFE_NO_PAD.encode(br#"{"exp":4102444801}"#));
        fs::write(
            temp.path().join("session.json"),
            json!({"access": old, "refresh": "old-refresh"}).to_string(),
        )
        .unwrap();
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let upstream = format!("http://{}", server.server_addr());
        let provider = Provider::configure(temp.path().into(), upstream, false);
        let result = std::thread::scope(|scope| {
            let new = new.clone();
            scope.spawn(move || {
                for (path, status, body) in [
                    ("/api/v0/skud/shared/", 401, json!({})),
                    (
                        "/api/v1/auth/refresh/",
                        200,
                        json!({"access":new,"refresh":"new-refresh"}),
                    ),
                    (
                        "/api/v0/skud/shared/",
                        200,
                        json!({"results":[{"id":123,"cctv_number":7}]}),
                    ),
                    (
                        "/api/v1/cctv/",
                        200,
                        json!([{"number":7,"token_l":"t","servers":{"domain":"ucams.ru","screenshot_domain":"ucams.ru"}}]),
                    ),
                ] {
                    let request = server
                        .recv_timeout(Duration::from_secs(3))
                        .unwrap()
                        .unwrap();
                    assert_eq!(request.url(), path);
                    request
                        .respond(
                            tiny_http::Response::from_string(body.to_string())
                                .with_status_code(status),
                        )
                        .unwrap();
                }
            });
            provider.catalog()
        })
        .unwrap();
        assert_eq!(
            result.source(&reference("123"), Media::Live).unwrap(),
            "https://ucams.ru/7/index.m3u8?token=t&tracks=v1a1"
        );
        let saved: Tokens =
            serde_json::from_reader(File::open(temp.path().join("session.json")).unwrap()).unwrap();
        assert_eq!(saved.access, new);
        assert_eq!(saved.refresh, "new-refresh");
    }
}
