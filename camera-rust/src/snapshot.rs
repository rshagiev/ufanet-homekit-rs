use crate::media::CameraSource;
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    sync::Mutex,
    time::{Duration, Instant},
};

const LIMIT: u64 = 2 * 1024 * 1024;
const TTL: Duration = Duration::from_secs(3);
type Error = Box<dyn std::error::Error + Send + Sync>;

#[derive(Deserialize)]
struct Request {
    aid: u64,
    #[serde(rename = "resource-type")]
    resource: String,
    #[serde(rename = "image-width")]
    width: u16,
    #[serde(rename = "image-height")]
    height: u16,
}

struct Snapshot {
    url: String,
    cache: Mutex<Option<(Instant, Vec<u8>)>>,
}

pub struct Snapshots {
    relay: ureq::Agent,
    cameras: BTreeMap<u64, Snapshot>,
}

impl Snapshots {
    pub fn new(cameras: &BTreeMap<u64, CameraSource>) -> Self {
        let relay = ureq::Agent::config_builder()
            .proxy(None)
            .max_redirects(0)
            .timeout_global(Some(Duration::from_millis(7500)))
            .build()
            .into();
        let cameras = cameras
            .iter()
            .map(|(aid, camera)| {
                (
                    *aid,
                    Snapshot {
                        url: camera.jpeg_url(),
                        cache: Mutex::new(None),
                    },
                )
            })
            .collect();
        Self { relay, cameras }
    }

    // Call on a blocking worker. The provider already supplies a downscaled JPEG.
    pub fn get(&self, payload: &[u8]) -> Result<Vec<u8>, Error> {
        let request: Request = serde_json::from_slice(payload)?;
        if request.resource != "image"
            || !(1..=4096).contains(&request.width)
            || !(1..=4096).contains(&request.height)
        {
            return Err("invalid HomeKit photo request".into());
        }
        let camera = self
            .cameras
            .get(&request.aid)
            .ok_or("unknown HomeKit camera")?;
        let mut cache = camera
            .cache
            .lock()
            .map_err(|_| "camera photo cache unavailable")?;
        if let Some((sampled, jpeg)) = &*cache
            && sampled.elapsed() < TTL
        {
            return Ok(jpeg.clone());
        }

        let mut response = self.relay.get(&camera.url).call()?;
        if response.status() != 200
            || response
                .headers()
                .get("content-type")
                .is_none_or(|value| value != "image/jpeg")
        {
            return Err("Ufanet did not return a JPEG".into());
        }
        let jpeg = response
            .body_mut()
            .with_config()
            .limit(LIMIT)
            .read_to_vec()?;
        if !jpeg.starts_with(b"\xff\xd8\xff") || !jpeg.ends_with(b"\xff\xd9") {
            return Err("invalid Ufanet JPEG".into());
        }
        *cache = Some((Instant::now(), jpeg.clone()));
        Ok(jpeg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        net::TcpListener,
        thread,
    };

    #[test]
    fn routes_the_paired_camera_and_reuses_its_jpeg() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                socket.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
            }
            assert!(request.starts_with(b"GET /camera/aabbccddeeff/snapshot.jpg HTTP/1.1\r\n"));
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nContent-Type: image/jpeg\r\nConnection: close\r\n\r\n\xff\xd8\xff\xff\xd9").unwrap();
        });
        let photos = Snapshots::new(&BTreeMap::from([(
            2,
            CameraSource::new(port, "aabbccddeeff", None).unwrap(),
        )]));
        assert!(
            photos
                .get(br#"{"aid":3,"resource-type":"image","image-width":320,"image-height":200}"#)
                .is_err()
        );
        let request = br#"{"aid":2,"resource-type":"image","image-width":320,"image-height":200}"#;
        assert_eq!(photos.get(request).unwrap(), b"\xff\xd8\xff\xff\xd9");
        server.join().unwrap();
        assert_eq!(photos.get(request).unwrap(), b"\xff\xd8\xff\xff\xd9");
    }
}
