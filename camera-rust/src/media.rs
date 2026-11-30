use crate::protocol::{Audio, Command, Endpoints, Selection, Setup, SrtpKeys};
use std::net::SocketAddr;

const SUITE: &str = "AES_CM_128_HMAC_SHA1_80";

pub struct CameraSource {
    relay: u16,
    reference: String,
    microphone: Option<u16>,
}

impl CameraSource {
    pub fn new(relay: u16, reference: &str, microphone: Option<u16>) -> Result<Self, &'static str> {
        if relay == 0
            || microphone == Some(0)
            || reference.len() != 12
            || !reference
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err("invalid Ufanet camera source");
        }
        Ok(Self {
            relay,
            reference: reference.to_owned(),
            microphone,
        })
    }

    pub fn jpeg_url(&self) -> String {
        format!(
            "http://127.0.0.1:{}/camera/{}/snapshot.jpg",
            self.relay, self.reference
        )
    }

    fn live_url(&self) -> String {
        format!(
            "http://127.0.0.1:{}/camera/{}/live.m3u8",
            self.relay, self.reference
        )
    }

    pub fn ffmpeg(
        &self,
        setup: &Setup,
        endpoints: &Endpoints,
        selection: &Selection,
    ) -> Result<StreamMedia, &'static str> {
        if setup.session != selection.session {
            return Err("selected stream does not match the prepared session");
        }
        let Command::Start {
            video,
            video_payload_type,
            mtu,
            audio,
        } = &selection.command
        else {
            return Err("expected start for a prepared stream");
        };
        if audio.sample_rate != 16000 {
            return Err("Ufanet advertises 16 kHz AAC-ELD");
        }

        let mut outbound = args(&[
            "-hide_banner",
            "-nostdin",
            "-loglevel",
            "error",
            "-threads",
            "1",
        ]);
        if self.microphone.is_some() {
            outbound.extend(args(&["-live_start_index", "-1"]));
        }
        outbound.extend(args(&[
            "-analyzeduration",
            "2500000",
            "-probesize",
            "2000000",
            "-i",
        ]));
        outbound.push(self.live_url());

        outbound.extend(args(&[
            "-map", "0:v:0", "-an", "-sn", "-dn", "-c:v", "copy",
        ]));
        outbound.extend(rtp_output(
            setup.video,
            &setup.video_keys,
            *video_payload_type,
            endpoints.video_ssrc,
            *mtu,
        ));
        outbound.extend(args(&[
            "-map",
            "0:a:0",
            "-vn",
            "-sn",
            "-dn",
            "-c:a",
            "libfdk_aac",
            "-profile:a",
            "aac_eld",
            "-flags",
            "+global_header",
            "-ar",
            "16000",
            "-ac",
            "1",
            "-b:a",
        ]));
        outbound.push(format!("{}k", audio.bit_rate));
        outbound.extend(rtp_output(
            setup.audio,
            &setup.audio_keys,
            audio.payload_type,
            endpoints.audio_ssrc,
            188,
        ));
        outbound.extend(args(&["-progress", "pipe:1"]));

        let rtcp_idle_seconds = if self.microphone.is_some() {
            (video.rtcp_interval * 5.0).max(25.0)
        } else {
            video.rtcp_interval * 5.0
        };
        let microphone = self
            .microphone
            .map(|port| return_audio(setup, endpoints, audio, port));
        Ok(StreamMedia {
            outbound,
            microphone,
            rtcp_idle_seconds,
        })
    }
}

pub struct StreamMedia {
    pub outbound: Vec<String>,
    pub microphone: Option<ReturnAudio>,
    pub rtcp_idle_seconds: f32,
}

pub struct ReturnAudio {
    pub args: Vec<String>,
    pub sdp: String,
}

fn args(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn rtp_output(
    destination: SocketAddr,
    keys: &SrtpKeys,
    payload: u8,
    ssrc: u32,
    size: u16,
) -> Vec<String> {
    let mut output = args(&[
        "-payload_type",
        &payload.to_string(),
        "-ssrc",
        &ssrc.to_string(),
        "-f",
        "rtp",
        "-srtp_out_suite",
        SUITE,
        "-srtp_out_params",
    ]);
    output.push(keys.encoded());
    output.push(format!(
        "srtp://{destination}?rtcpport={}&pkt_size={size}",
        destination.port()
    ));
    output
}

fn return_audio(setup: &Setup, endpoints: &Endpoints, audio: &Audio, port: u16) -> ReturnAudio {
    let target = format!("udp://127.0.0.1:{port}?pkt_size=320");
    let args = args(&[
        "-hide_banner",
        "-loglevel",
        "error",
        "-stats_period",
        "0.5",
        "-progress",
        "pipe:1",
        "-analyzeduration",
        "200000",
        "-probesize",
        "4096",
        "-max_delay",
        "100000",
        "-protocol_whitelist",
        "pipe,udp,rtp,file,crypto",
        "-f",
        "sdp",
        "-c:a",
        "libfdk_aac",
        "-i",
        "pipe:0",
        "-vn",
        "-ac",
        "1",
        "-ar",
        "8000",
        "-c:a",
        "pcm_s16le",
        "-f",
        "s16le",
        "-flush_packets",
        "1",
        &target,
    ]);
    let family = if setup.audio.is_ipv6() { "IP6" } else { "IP4" };
    let remote = setup.audio.ip();
    let payload = audio.payload_type;
    let key = setup.audio_keys.encoded();
    let media_port = endpoints.audio_port;
    let sdp = format!(
        concat!(
            "v=0\r\n",
            "o=- 0 0 IN {family} {remote}\r\n",
            "s=Talk\r\n",
            "c=IN {family} {remote}\r\n",
            "t=0 0\r\n",
            "m=audio {media_port} RTP/AVP {payload}\r\n",
            "b=AS:24\r\n",
            "a=rtpmap:{payload} MPEG4-GENERIC/16000/1\r\n",
            "a=rtcp-mux\r\n",
            "a=fmtp:{payload} profile-level-id=1;mode=AAC-hbr;sizelength=13;indexlength=3;indexdeltalength=3;config=F8F0212C00BC00\r\n",
            "a=crypto:1 {suite} inline:{key}\r\n",
        ),
        family = family,
        remote = remote,
        media_port = media_port,
        payload = payload,
        suite = SUITE,
        key = key
    );
    ReturnAudio { args, sdp }
}
