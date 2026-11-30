use serde::Deserialize;
use std::{
    collections::HashSet,
    io::{self, BufRead, BufReader, Read, Write},
    net::{IpAddr, Ipv4Addr, SocketAddr},
    thread,
    time::Duration,
};
use tokio::{
    sync::mpsc,
    time::{self, MissedTickBehavior},
};
use tokio_util::sync::CancellationToken;
use wavekat_sip::{
    AudioCodec, Call, CodecList, Registrar, SipAccount, SipEndpoint, TlsPolicy, Transport,
    re_exports::StatusCode,
};

const FRAME_BYTES: usize = 320;
const SAMPLES_PER_FRAME: u32 = 160;
const MAX_HEADER: u64 = 2_048;
const OFFER: Duration = Duration::from_secs(27);
const IDLE: Duration = Duration::from_secs(12);
const CALL_LIMIT: Duration = Duration::from_secs(85);
type Frame = [u8; FRAME_BYTES];
type Error = Box<dyn std::error::Error + Send + Sync>;

#[derive(Deserialize)]
struct Input {
    server: String,
    username: String,
    password: String,
    #[serde(default)]
    transport: String,
    bind: Ipv4Addr,
}

impl Input {
    fn account(self) -> Result<(SipAccount, IpAddr), Error> {
        let input = self.server.to_ascii_lowercase();
        let input = input.strip_prefix("sip:").unwrap_or(&input);
        let (host, port) = match input.split_once(':') {
            Some((host, port)) => (
                host,
                Some(port.parse::<u16>().map_err(|_| "invalid SIP port")?),
            ),
            None => (input, None),
        };
        let Some(first) = host.as_bytes().first() else {
            return Err("invalid account settings".into());
        };
        if !first.is_ascii_alphanumeric()
            || !host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
            || self.username.is_empty()
            || self.username.len() > 128
            || !self
                .username
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'+' | b'%' | b'-'))
            || self.password.is_empty()
            || self.password.len() > 256
            || port == Some(0)
        {
            return Err("invalid account settings".into());
        }
        let transport = match self.transport.to_ascii_lowercase().as_str() {
            "" | "udp" => Transport::Udp,
            "tcp" => Transport::Tcp,
            "tls" => Transport::Tls,
            _ => return Err("unsupported SIP transport".into()),
        };
        let account = SipAccount {
            display_name: self.username.clone(),
            username: self.username,
            password: self.password,
            domain: host.to_owned(),
            auth_username: None,
            server: None,
            port: Some(port.unwrap_or(if transport == Transport::Tls {
                5061
            } else {
                5060
            })),
            transport,
            tls_policy: TlsPolicy::default(),
        };
        Ok((account, self.bind.into()))
    }
}

fn status(value: &str) {
    let mut output = io::stdout().lock();
    let _ = writeln!(output, "{value}");
    let _ = output.flush();
}

async fn run(
    mut account: SipAccount,
    bind: IpAddr,
    mut frames: mpsc::Receiver<Frame>,
    cancel: CancellationToken,
) -> Result<(), Error> {
    let resolved = time::timeout(
        Duration::from_secs(5),
        tokio::net::lookup_host((account.domain.as_str(), account.port())),
    )
    .await
    .map_err(|_| "SIP DNS failed")?
    .map_err(|_| "SIP DNS failed")?;
    let mut addresses = resolved.filter(SocketAddr::is_ipv4);
    let first = addresses.next().ok_or("SIP DNS failed")?;
    let allowed: HashSet<_> = addresses
        .map(|addr| addr.ip())
        .chain([first.ip()])
        .collect();
    account.server = Some(first.ip().to_string());

    let endpoint = time::timeout(
        Duration::from_secs(12),
        SipEndpoint::new_bound(
            &account,
            Some(&account.username),
            Some(bind),
            cancel.clone(),
        ),
    )
    .await
    .map_err(|_| "SIP listener failed")?
    .map_err(|_| "SIP listener failed")?;
    let codecs = CodecList::new([AudioCodec::Pcmu, AudioCodec::Pcma])?;
    endpoint.set_codecs(codecs);
    let registrar = Registrar::new(account.clone(), endpoint.clone(), cancel.clone(), 45, 45)
        .map_err(|_| "SIP registration failed")?;
    time::timeout(Duration::from_secs(12), registrar.register())
        .await
        .map_err(|_| "SIP registration failed")?
        .map_err(|_| "SIP registration failed")?;
    status("registered");

    loop {
        let Some(incoming) = endpoint.next_incoming_call().await else {
            return Ok(());
        };
        if !allowed.contains(&incoming.source().ip())
            || incoming.recipient() != Some(account.username.as_str())
        {
            let _ = incoming.reject(StatusCode::BusyHere).await;
            continue;
        }
        if !matches!(incoming.remote_media.addr, IpAddr::V4(ip) if !ip.is_unspecified() && !ip.is_multicast())
            || incoming.remote_media.port == 0
            || endpoint.codecs().select(&incoming.remote_media).is_none()
        {
            let _ = incoming.reject(StatusCode::NotAcceptableHere).await;
            status("codec-unsupported");
            return Ok(());
        }
        incoming.ring().await.map_err(|_| "answer-failed")?;
        status("ringing");
        let turned_off = incoming.cancelled();
        let first = tokio::select! {
            _ = turned_off.cancelled() => return Ok(()),
            first = time::timeout(OFFER, frames.recv()) => first.ok().flatten(),
        };
        let Some(first) = first else {
            let _ = incoming.reject(StatusCode::TemporarilyUnavailable).await;
            return Ok(());
        };

        let mut call = incoming.accept().await.map_err(|_| "answer-failed")?;
        status("answered");
        let result = relay(&call, first, &mut frames).await;
        if !call.terminated().is_cancelled() {
            let _ = time::timeout(Duration::from_secs(2), call.hangup()).await;
        }
        return result;
    }
}

async fn relay(call: &Call, first: Frame, frames: &mut mpsc::Receiver<Frame>) -> Result<(), Error> {
    let media = &call.remote_media;
    let codec = media.codec.ok_or("codec-unsupported")?;
    let peer = SocketAddr::new(media.addr, media.port);
    let ended = call.terminated();
    let mut rtp = Rtp::new(codec)?;
    let mut clock = time::interval(Duration::from_millis(20));
    clock.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut frame = first;
    loop {
        tokio::select! {
            _ = ended.cancelled() => return Ok(()),
            _ = clock.tick() => {}
        }
        let encoded = rtp.encode(&frame);
        call.rtp_socket
            .send_to(&encoded, peer)
            .await
            .map_err(|_| "RTP transmission failed")?;
        match tokio::select! {
            _ = ended.cancelled() => None,
            input = time::timeout(IDLE, frames.recv()) => input.ok().flatten(),
        } {
            Some(input) => frame = input,
            None => return Ok(()),
        }
    }
}

struct Rtp {
    codec: AudioCodec,
    sequence: u16,
    timestamp: u32,
    source: [u8; 4],
}

impl Rtp {
    fn new(codec: AudioCodec) -> Result<Self, Error> {
        let mut bytes = [0; 10];
        getrandom::fill(&mut bytes).map_err(|_| "RTP initialization failed")?;
        Ok(Self {
            codec,
            sequence: u16::from_be_bytes([bytes[0], bytes[1]]),
            timestamp: u32::from_be_bytes([bytes[2], bytes[3], bytes[4], bytes[5]]),
            source: [bytes[6], bytes[7], bytes[8], bytes[9]],
        })
    }

    fn encode(&mut self, pcm: &Frame) -> [u8; 172] {
        let mut packet = [0; 172];
        packet[0] = 0x80;
        packet[1] = self.codec.payload_type();
        packet[2..4].copy_from_slice(&self.sequence.to_be_bytes());
        packet[4..8].copy_from_slice(&self.timestamp.to_be_bytes());
        packet[8..12].copy_from_slice(&self.source);
        for (pair, encoded) in pcm.chunks_exact(2).zip(&mut packet[12..]) {
            let sample = i16::from_le_bytes([pair[0], pair[1]]);
            *encoded = g711(sample, self.codec);
        }
        self.sequence = self.sequence.wrapping_add(1);
        self.timestamp = self.timestamp.wrapping_add(SAMPLES_PER_FRAME);
        packet
    }
}

fn g711(sample: i16, codec: AudioCodec) -> u8 {
    let sample = i32::from(sample);
    let sign = if sample >= 0 { 0x80 } else { 0 };
    let magnitude = if sample >= 0 { sample } else { -sample - 1 } as u32;
    match codec {
        AudioCodec::Pcma => {
            let exponent = if magnitude >= 256 {
                (31 - magnitude.leading_zeros()) - 7
            } else {
                0
            };
            let quantization = (magnitude >> if exponent == 0 { 4 } else { exponent + 3 }) & 0x0f;
            (sign | ((exponent as u8) << 4) | (quantization as u8)) ^ 0x55
        }
        AudioCodec::Pcmu => {
            let pcm = magnitude.min(32635) + 132;
            let exponent = (31 - pcm.leading_zeros()) - 7;
            let quantization = (pcm >> (exponent + 3)) & 0x0f;
            (sign | ((exponent as u8) << 4) | (quantization as u8)) ^ 0x7f
        }
        _ => unreachable!("endpoint only negotiates G.711"),
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("--version") => {
            status("kn1012-ufanet-talkback 1");
            return;
        }
        Some("--transports") => {
            status("udp tcp tls");
            return;
        }
        _ => (),
    }
    if let Err(error) = start().await {
        status(&error.to_string());
        std::process::exit(1);
    }
}

async fn start() -> Result<(), Error> {
    let mut input = BufReader::new(io::stdin());
    let mut line = Vec::new();
    (&mut input).take(MAX_HEADER).read_until(b'\n', &mut line)?;
    if line.last() != Some(&b'\n') {
        return Err("missing account message".into());
    }
    let config: Input = serde_json::from_slice(&line).map_err(|_| "invalid account message")?;
    let (account, bind) = config.account()?;
    let (send, frames) = mpsc::channel(2);
    thread::spawn(move || {
        let mut frame = [0; FRAME_BYTES];
        while input.read_exact(&mut frame).is_ok() && send.blocking_send(frame).is_ok() {}
    });
    let cancel = CancellationToken::new();
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let result = tokio::select! {
        result = time::timeout(CALL_LIMIT, run(account, bind, frames, cancel.clone())) => result.unwrap_or(Ok(())),
        _ = tokio::signal::ctrl_c() => Ok(()),
        _ = sigterm.recv() => Ok(()),
    };
    cancel.cancel();
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_reference_g711_samples() {
        let samples = [0, 1, -1, 1000, -1000, 3000, -3000, 32767, -32768];
        let encoded = |codec| samples.map(|sample| g711(sample, codec));
        assert_eq!(
            encoded(AudioCodec::Pcma),
            [0xd5, 0xd5, 0x55, 0xfa, 0x7a, 0x92, 0x12, 0xaa, 0x2a]
        );
        assert_eq!(
            encoded(AudioCodec::Pcmu),
            [0xff, 0xff, 0x7f, 0xce, 0x4e, 0xb7, 0x37, 0x80, 0x00]
        );
    }

    #[test]
    fn advances_rtp_counters_and_keeps_payload_type() {
        let mut rtp = Rtp {
            codec: AudioCodec::Pcma,
            sequence: 65535,
            timestamp: 80,
            source: [1, 2, 3, 4],
        };
        let first = rtp.encode(&[0; FRAME_BYTES]);
        let next = rtp.encode(&[0; FRAME_BYTES]);
        assert_eq!(first[..12], [0x80, 8, 255, 255, 0, 0, 0, 80, 1, 2, 3, 4]);
        assert_eq!(next[..12], [0x80, 8, 0, 0, 0, 0, 0, 240, 1, 2, 3, 4]);
        assert_eq!(next[12..], [0xd5; 160]);
    }
}

#[cfg(test)]
mod stream_tests;
