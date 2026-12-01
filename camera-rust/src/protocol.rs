// HomeKit camera TLV fields are referenced against HAP-NodeJS RTPStreamManagement.
use base64::{Engine, engine::general_purpose::STANDARD};
use std::{
    collections::BTreeMap,
    net::{IpAddr, SocketAddr},
};

type Result<T> = std::result::Result<T, &'static str>;
pub type SessionId = [u8; 16];
const AES_CM_128_HMAC_SHA1_80: u8 = 0;
const MAX_WIRE_STRING: usize = 4096;

struct Tlv<'a>(BTreeMap<u8, &'a [u8]>);

impl<'a> Tlv<'a> {
    fn parse(mut input: &'a [u8]) -> Result<Self> {
        let mut fields = BTreeMap::new();
        while let Some((&kind, rest)) = input.split_first() {
            let (&size, value) = rest.split_first().ok_or("truncated TLV field")?;
            let (value, remaining) = value
                .split_at_checked(usize::from(size))
                .ok_or("invalid TLV length")?;
            if fields.insert(kind, value).is_some() {
                return Err("duplicate TLV field");
            }
            input = remaining;
        }
        Ok(Self(fields))
    }

    fn get(&self, field: u8) -> Result<&'a [u8]> {
        self.0.get(&field).copied().ok_or("missing TLV field")
    }

    fn fixed<const SIZE: usize>(&self, field: u8) -> Result<[u8; SIZE]> {
        self.get(field)?
            .try_into()
            .map_err(|_| "unexpected TLV field length")
    }

    fn byte(&self, field: u8) -> Result<u8> {
        self.fixed::<1>(field).map(|[value]| value)
    }

    fn short(&self, field: u8) -> Result<u16> {
        Ok(u16::from_le_bytes(self.fixed(field)?))
    }

    fn word(&self, field: u8) -> Result<u32> {
        Ok(u32::from_le_bytes(self.fixed(field)?))
    }

    fn sub(&self, field: u8) -> Result<Self> {
        Self::parse(self.get(field)?)
    }
}

fn binary(value: &str) -> Result<Vec<u8>> {
    if value.len() > MAX_WIRE_STRING {
        return Err("camera request is too large");
    }
    STANDARD
        .decode(value)
        .map_err(|_| "invalid Base64 camera request")
}

fn tlv(fields: &[(u8, &[u8])]) -> Vec<u8> {
    fields.iter().fold(Vec::new(), |mut output, (tag, value)| {
        output.extend([
            *tag,
            u8::try_from(value.len()).expect("bounded camera response field"),
        ]);
        output.extend_from_slice(value);
        output
    })
}

pub struct SrtpKeys {
    key: [u8; 16],
    salt: [u8; 14],
}

impl SrtpKeys {
    fn parse(fields: Tlv<'_>) -> Result<Self> {
        if fields.byte(1)? != AES_CM_128_HMAC_SHA1_80 {
            return Err("unsupported camera SRTP suite");
        }
        Ok(Self {
            key: fields.fixed(2)?,
            salt: fields.fixed(3)?,
        })
    }

    fn wire(&self) -> Vec<u8> {
        tlv(&[
            (1, &[AES_CM_128_HMAC_SHA1_80]),
            (2, &self.key),
            (3, &self.salt),
        ])
    }

    pub fn encoded(&self) -> String {
        let mut out = [0; 30];
        out[..16].copy_from_slice(&self.key);
        out[16..].copy_from_slice(&self.salt);
        STANDARD.encode(out)
    }
}

pub struct Setup {
    pub session: SessionId,
    pub video: SocketAddr,
    pub audio: SocketAddr,
    pub video_keys: SrtpKeys,
    pub audio_keys: SrtpKeys,
}

pub struct Endpoints {
    pub address: IpAddr,
    pub video_port: u16,
    pub audio_port: u16,
    pub video_ssrc: u32,
    pub audio_ssrc: u32,
}

impl Setup {
    pub fn parse(value: &str) -> Result<Self> {
        let binary = binary(value)?;
        let request = Tlv::parse(&binary)?;
        let address = request.sub(3)?;
        let ip: IpAddr = std::str::from_utf8(address.get(2)?)
            .ok()
            .and_then(|value| value.parse().ok())
            .ok_or("invalid camera controller address")?;
        let video_port = address.short(3)?;
        let audio_port = address.short(4)?;
        if address.byte(1)? != u8::from(ip.is_ipv6())
            || ip.is_unspecified()
            || ip.is_multicast()
            || video_port == 0
            || audio_port == 0
        {
            return Err("invalid camera controller endpoint");
        }
        Ok(Self {
            session: request.fixed(1)?,
            video: (ip, video_port).into(),
            audio: (ip, audio_port).into(),
            video_keys: SrtpKeys::parse(request.sub(4)?)?,
            audio_keys: SrtpKeys::parse(request.sub(5)?)?,
        })
    }

    pub fn accepted(&self, endpoints: &Endpoints) -> Result<String> {
        if endpoints.address.is_ipv6() != self.video.is_ipv6()
            || endpoints.address.is_unspecified()
            || endpoints.video_port == 0
            || endpoints.audio_port == 0
        {
            return Err("invalid camera source endpoint");
        }
        let address = tlv(&[
            (1, &[u8::from(endpoints.address.is_ipv6())]),
            (2, endpoints.address.to_string().as_bytes()),
            (3, &endpoints.video_port.to_le_bytes()),
            (4, &endpoints.audio_port.to_le_bytes()),
        ]);
        Ok(STANDARD.encode(tlv(&[
            (1, &self.session),
            (2, &[0]),
            (3, &address),
            (4, &self.video_keys.wire()),
            (5, &self.audio_keys.wire()),
            (6, &endpoints.video_ssrc.to_le_bytes()),
            (7, &endpoints.audio_ssrc.to_le_bytes()),
        ])))
    }

    pub fn busy(&self) -> String {
        STANDARD.encode(tlv(&[(1, &self.session), (2, &[1])]))
    }
}

#[derive(Debug, PartialEq)]
pub struct Video {
    pub width: u16,
    pub height: u16,
    pub fps: u8,
    pub bit_rate: u16,
    pub rtcp_interval: f32,
}

#[derive(Debug, PartialEq)]
pub struct Audio {
    pub channels: u8,
    pub sample_rate: u32,
    pub packet_time: u8,
    pub bit_rate: u16,
    pub rtcp_interval: f32,
    pub payload_type: u8,
    pub ssrc: u32,
}

#[derive(Debug, PartialEq)]
pub enum Command {
    Start {
        video: Video,
        video_payload_type: u8,
        mtu: u16,
        audio: Audio,
    },
    Stop,
    Reconfigure {
        video: Video,
    },
}

#[derive(Debug, PartialEq)]
pub struct Selection {
    pub session: SessionId,
    pub command: Command,
}

fn rtcp(rtp: &Tlv<'_>) -> Result<f32> {
    let value = f32::from_le_bytes(rtp.fixed(4)?);
    if !value.is_finite() || !(0.0..=120.0).contains(&value) {
        return Err("invalid RTCP interval");
    }
    Ok(if value == 0.0 { 0.5 } else { value })
}

fn payload_type(rtp: &Tlv<'_>) -> Result<u8> {
    let value = rtp.byte(1)?;
    if !(96..=127).contains(&value) {
        return Err("invalid camera RTP payload type");
    }
    Ok(value)
}

impl Video {
    fn parse(attributes: &Tlv<'_>, rtp: &Tlv<'_>) -> Result<Self> {
        let width = attributes.short(1)?;
        let height = attributes.short(2)?;
        let fps = attributes.byte(3)?;
        if !(1..=1920).contains(&width) || !(1..=1200).contains(&height) || !(1..=30).contains(&fps)
        {
            return Err("unsupported camera video dimensions or frame rate");
        }
        Ok(Self {
            width,
            height,
            fps,
            bit_rate: rtp.short(3)?,
            rtcp_interval: rtcp(rtp)?,
        })
    }
}

impl Audio {
    fn parse(audio: &Tlv<'_>) -> Result<Self> {
        if audio.byte(1)? != 2 {
            return Err("expected AAC-ELD audio selection");
        }
        let codec = audio.sub(2)?;
        let rtp = audio.sub(3)?;
        let channels = codec.byte(1)?;
        let packet_time = codec.byte(4)?;
        let sample_rate = match codec.byte(3)? {
            0 => 8000,
            1 => 16000,
            2 => 24000,
            _ => return Err("unsupported camera audio sample rate"),
        };
        if channels != 1 || !(1..=60).contains(&packet_time) {
            return Err("unsupported camera audio channels or packet time");
        }
        Ok(Self {
            channels,
            packet_time,
            sample_rate,
            bit_rate: rtp.short(3)?,
            rtcp_interval: rtcp(&rtp)?,
            payload_type: payload_type(&rtp)?,
            ssrc: rtp.word(2)?,
        })
    }
}

impl Selection {
    pub fn parse(value: &str, ipv6: bool) -> Result<Self> {
        let binary = binary(value)?;
        let message = Tlv::parse(&binary)?;
        let control = message.sub(1)?;
        let command = match control.byte(2)? {
            0 => Command::Stop,
            1 => {
                let settings = message.sub(2)?;
                if settings.byte(1)? != 0 {
                    return Err("expected H.264 video selection");
                }
                let rtp = settings.sub(4)?;
                let mtu = match rtp.0.get(&5) {
                    Some(_) => rtp.short(5)?,
                    None if ipv6 => 1228,
                    None => 1378,
                };
                if !(256..=1472).contains(&mtu) {
                    return Err("unsupported camera RTP MTU");
                }
                Command::Start {
                    video: Video::parse(&settings.sub(3)?, &rtp)?,
                    video_payload_type: payload_type(&rtp)?,
                    mtu,
                    audio: Audio::parse(&message.sub(3)?)?,
                }
            }
            4 => {
                let settings = message.sub(2)?;
                Command::Reconfigure {
                    video: Video::parse(&settings.sub(3)?, &settings.sub(4)?)?,
                }
            }
            _ => return Err("unsupported camera session command"),
        };
        Ok(Self {
            session: control.fixed(1)?,
            command,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Synthetic TLVs produced by HAP-NodeJS 2.3.0.
    const SETUP: &str = "ARAAESIzRFVmd4iZqrvM3e7/AxkBAQACDDE5Mi4xNjguMS40MgMCAMUEAgHFBCUBAQACEBEREREREREREREREREREREDDjMzMzMzMzMzMzMzMzMzBSUBAQACECIiIiIiIiIiIiIiIiIiIiIDDkRERERERERERERERERE";
    const RESPONSE: &str = "ARAAESIzRFVmd4iZqrvM3e7/AgEAAxgBAQACCzE5Mi4xNjguMS4xAwLY1gQC2dYEJQEBAAIQEREREREREREREREREREREQMOMzMzMzMzMzMzMzMzMzMFJQEBAAIQIiIiIiIiIiIiIiIiIiIiIgMOREREREREREREREREREQGBHhWNBIHBAQDAgE=";
    const START: &str = "ARUBEAARIjNEVWZ3iJmqu8zd7v8CAQECNAEBAAIJAQEBAgEBAwEAAwsBAgAFAgLQAgMBGQQXAQFjAgR4VjQSAwIABAQEAAAAPwUC2AQDLAEBAgIMAQEBAgEAAwEBBAEUAxYBAW4CBAQDAgEDAhgABAQAAAA/BgENBAEA";
    const RECONFIGURE: &str =
        "ARUBEAARIjNEVWZ3iJmqu8zd7v8CAQQCJgMLAQIABQIC0AIDARkEFwEBYwIEeFY0EgMCAAQEBAAAAD8FAtgE";
    const STOP: &str = "ARUBEAARIjNEVWZ3iJmqu8zd7v8CAQA=";

    #[test]
    fn matches_the_existing_hap_setup_response() {
        let setup = Setup::parse(SETUP).unwrap();
        assert_eq!(setup.video, "192.168.1.42:50432".parse().unwrap());
        assert_eq!(setup.audio, "192.168.1.42:50433".parse().unwrap());
        let endpoints = Endpoints {
            address: "192.168.1.1".parse().unwrap(),
            video_port: 55000,
            audio_port: 55001,
            video_ssrc: 0x1234_5678,
            audio_ssrc: 0x0102_0304,
        };
        assert_eq!(setup.accepted(&endpoints).unwrap(), RESPONSE);
        assert_eq!(setup.busy(), "ARAAESIzRFVmd4iZqrvM3e7/AgEB");
        let decoded = STANDARD.decode(setup.video_keys.encoded()).unwrap();
        assert_eq!(&decoded[..16], &[0x11; 16]);
        assert_eq!(&decoded[16..], &[0x33; 14]);
    }

    #[test]
    fn reads_selected_video_audio_and_session_commands() {
        let selected = Selection::parse(START, false).unwrap();
        assert_eq!(selected.session, Setup::parse(SETUP).unwrap().session);
        let Command::Start {
            video,
            video_payload_type,
            mtu,
            audio,
        } = selected.command
        else {
            panic!("fixture must start a stream");
        };
        assert_eq!((video.width, video.height, video.fps), (1280, 720, 25));
        assert_eq!((video_payload_type, mtu), (99, 1240));
        assert_eq!(
            (audio.sample_rate, audio.packet_time, audio.payload_type),
            (16000, 20, 110)
        );
        assert_eq!(
            Selection::parse(RECONFIGURE, false).unwrap().command,
            Command::Reconfigure { video }
        );
        assert_eq!(
            Selection::parse(STOP, false).unwrap().command,
            Command::Stop
        );
    }

    #[test]
    fn rejects_invalid_or_ambiguous_requests() {
        let mut invalid = binary(SETUP).unwrap();
        invalid.pop();
        assert!(Setup::parse(&STANDARD.encode(invalid)).is_err());
        let mut invalid = binary(SETUP).unwrap();
        invalid.extend_from_slice(&[1, 1, 1]);
        assert!(Setup::parse(&STANDARD.encode(invalid)).is_err());
        assert!(Selection::parse("invalid", false).is_err());
    }

    #[test]
    fn uses_negotiated_media_and_limits_talkback_to_its_camera() {
        let setup = Setup::parse(SETUP).unwrap();
        let selection = Selection::parse(START, false).unwrap();
        let endpoints = Endpoints {
            address: "192.168.1.1".parse().unwrap(),
            video_port: 55000,
            audio_port: 55001,
            video_ssrc: 12,
            audio_ssrc: 14,
        };
        let camera = crate::media::CameraSource::new(63321, "012345abcdef", Some(55500)).unwrap();
        let video = "127.0.0.1:56000".parse().unwrap();
        let audio = "127.0.0.1:56001".parse().unwrap();
        let media = camera
            .ffmpeg(&setup, &endpoints, &selection, video, audio, 56002)
            .unwrap();
        assert_eq!(
            camera.jpeg_url(),
            "http://127.0.0.1:63321/camera/012345abcdef/snapshot.jpg"
        );
        assert!(
            media
                .hls
                .iter()
                .take_while(|arg| *arg != "-i")
                .any(|arg| arg == "-re")
        );
        assert!(
            media.outbound.windows(2).any(|args| {
                args == ["-i", "http://127.0.0.1:63321/camera/012345abcdef/live.mp4"]
            })
        );
        assert!(
            media
                .outbound
                .windows(2)
                .any(|args| args == ["-c:v", "copy"])
        );
        assert!(media.outbound.windows(2).any(|args| {
            args == [
                "-af",
                "aresample=16000:async=1,highpass=f=145:poles=2,asetnsamples=n=512:p=0,arealtime",
            ]
        }));
        assert!(
            media
                .outbound
                .windows(2)
                .any(|args| args == ["-payload_type", "99"])
        );
        assert!(
            media
                .outbound
                .iter()
                .any(|arg| arg == "srtp://127.0.0.1:56000?rtcpport=56000&pkt_size=1240")
        );
        let microphone = media.microphone.unwrap();
        assert_eq!(
            microphone.args.last().unwrap(),
            "udp://127.0.0.1:55500?pkt_size=320"
        );
        assert!(microphone.sdp.contains("m=audio 56002 RTP/AVP 110\r\n"));
        assert!(
            microphone
                .sdp
                .contains("a=rtpmap:110 MPEG4-GENERIC/16000/1\r\n")
        );
        assert_eq!(media.rtcp_idle_seconds, 25.0);
        let other = crate::media::CameraSource::new(63321, "fedcba987654", None).unwrap();
        let other_media = other
            .ffmpeg(&setup, &endpoints, &selection, video, audio, 56002)
            .unwrap();
        assert!(other_media.microphone.is_none());
        assert!(
            other_media
                .hls
                .iter()
                .take_while(|arg| *arg != "-i")
                .any(|arg| arg == "-re")
        );
        let mut thirty_ms = Selection::parse(START, false).unwrap();
        let Command::Start { audio: config, .. } = &mut thirty_ms.command else {
            panic!("expected start fixture");
        };
        config.packet_time = 30;
        let media = camera
            .ffmpeg(&setup, &endpoints, &thirty_ms, video, audio, 56002)
            .unwrap();
        assert!(
            media
                .outbound
                .windows(2)
                .any(|args| args == ["-frame_length", "480"])
        );
        assert!(
            media
                .outbound
                .iter()
                .any(|arg| arg.contains("asetnsamples=n=480:"))
        );
    }
}
