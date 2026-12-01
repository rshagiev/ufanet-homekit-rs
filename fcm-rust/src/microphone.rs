use crate::Error;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{net::Ipv4Addr, process::Stdio, time::Duration};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{TcpStream, UdpSocket},
    process::Command,
    sync::mpsc,
    task::JoinHandle,
    time::{Instant, timeout},
};

const PCM_BYTES: usize = 320;
const RUST_SIP: &str = "/ufanet/talkback-sip-rust";
type Frame = [u8; PCM_BYTES];

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Transport {
    Udp,
    Tcp,
    Tls,
}

#[derive(Serialize)]
struct Account {
    server: String,
    transport: Transport,
    bind: Ipv4Addr,
    username: String,
    password: String,
}

fn allowed_server(address: &str) -> bool {
    let host = match address.split_once(':') {
        Some((host, port)) if port.parse::<u16>().is_ok_and(|value| value != 0) => host,
        Some(_) => return false,
        None => address,
    };

    if let Ok(ip) = host.parse::<Ipv4Addr>() {
        let [a, b, c, _] = ip.octets();
        return !ip.is_loopback()
            && !ip.is_private()
            && !ip.is_link_local()
            && !ip.is_documentation()
            && !matches!(
                (a, b, c),
                (0 | 224..=255, _, _)
                    | (100, 64..=127, _)
                    | (192, 0, 0)
                    | (192, 88, 99)
                    | (198, 18..=19, _)
            );
    }
    host.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
        && (host.ends_with(".ufanet.ru") || host.ends_with(".ucams.ru"))
        && host
            .split('.')
            .all(|part| !part.is_empty() && !part.starts_with('-') && !part.ends_with('-'))
}

struct Offer {
    called: OffsetDateTime,
    remaining: Duration,
    account: Account,
}

fn offer(payload: &[u8], panel: &str, bind: Ipv4Addr, now: OffsetDateTime) -> Option<Offer> {
    let envelope: Value = serde_json::from_slice(payload).ok()?;
    let data = &envelope["data"];
    let id = &data["skud_id"];
    let matches_panel = id.as_str().is_some_and(|id| id == panel)
        || id.as_u64().is_some_and(|id| id.to_string() == panel);
    if data["reason"] != "sip" || !matches_panel {
        return None;
    }
    let timestamp = data["time"].as_str()?.replace(' ', "T");
    let called = OffsetDateTime::parse(&timestamp, &Rfc3339).ok()?;
    let age = (now - called).as_seconds_f64();
    if !(-5.0..=25.0).contains(&age) {
        return None;
    }
    let address = data["server"].as_str()?.to_ascii_lowercase();
    let address = address.strip_prefix("sip:").unwrap_or(&address);
    if !allowed_server(address) {
        return None;
    }
    let transport = match data["transport"]
        .as_str()
        .unwrap_or("udp")
        .to_ascii_lowercase()
        .as_str()
    {
        "udp" => Transport::Udp,
        "tcp" => Transport::Tcp,
        "tls" => Transport::Tls,
        _ => return None,
    };
    let username = data["username"]
        .as_str()
        .filter(|value| !value.is_empty() && value.len() <= 128)?;
    let password = data["password"]
        .as_str()
        .filter(|value| !value.is_empty() && value.len() <= 256)?;
    Some(Offer {
        called,
        remaining: Duration::from_secs_f64((25.0 - age).min(25.0)),
        account: Account {
            server: address.into(),
            transport,
            bind,
            username: username.into(),
            password: password.into(),
        },
    })
}

fn has_voice(packet: &[u8]) -> bool {
    packet
        .chunks_exact(2)
        .any(|pair| i16::from_le_bytes([pair[0], pair[1]]).unsigned_abs() > 128)
}

async fn signal_doorbell(
    port: u16,
    reference: String,
    called: OffsetDateTime,
) -> Result<(), Error> {
    let mut relay = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?;
    let timestamp = called.unix_timestamp_nanos().div_euclid(1_000_000);
    let request = format!(
        "POST /doorbell-push/{reference}/{timestamp} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    relay.write_all(request.as_bytes()).await?;
    let mut status = String::new();
    BufReader::new(relay).read_line(&mut status).await?;
    if status.split_whitespace().nth(1) != Some("204") {
        return Err("doorbell relay did not acknowledge push".into());
    }
    Ok(())
}

async fn sip(
    account: Account,
    first: Frame,
    mut audio: mpsc::Receiver<Frame>,
) -> Result<(), Error> {
    let mut child = Command::new(RUST_SIP)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    println!("Ufanet talkback: Rust SIP engine started");
    let mut input = child.stdin.take().ok_or("missing SIP input")?;
    let mut status = BufReader::new(child.stdout.take().ok_or("missing SIP output")?).lines();
    let mut command = serde_json::to_vec(&account)?;
    command.push(b'\n');
    input.write_all(&command).await?;
    let mut ringing = false;
    loop {
        tokio::select! {
            line = status.next_line() => {
                let Some(line) = line? else { break; };
                match line.as_str() {
                    "ringing" if !ringing => {
                        println!("Ufanet talkback: ringing");
                        input.write_all(&first).await?;
                        ringing = true;
                    }
                    "registered" | "answered" | "answer-failed" | "codec-unsupported" |
                    "SIP DNS failed" | "SIP listener failed" | "SIP registration failed" => {
                        println!("Ufanet talkback: {line}");
                    }
                    _ => (),
                }
            },
            frame = audio.recv(), if ringing => {
                let Some(frame) = frame else { break; };
                timeout(Duration::from_secs(1), input.write_all(&frame)).await??;
            },
        }
    }
    let result = child.wait().await?;
    if !result.success() {
        return Err("SIP child exited with an error".into());
    }
    Ok(())
}

pub async fn listen(
    socket: UdpSocket,
    mut offers: mpsc::Receiver<Vec<u8>>,
    panel: String,
    bind: Ipv4Addr,
    reference: &str,
    doorbell_relay: Option<u16>,
) -> Result<(), Error> {
    let mut pending = None::<(Account, Instant)>;
    let mut newest = None;
    let mut task = None::<JoinHandle<()>>;
    let mut tx = None::<mpsc::Sender<Frame>>;
    let mut partial = Vec::with_capacity(PCM_BYTES + 4096);
    let mut packet = [0; 4097];
    let mut last_pcm = None::<Instant>;
    loop {
        tokio::select! {
            payload = offers.recv() => {
                let Some(payload) = payload else { return Err("FCM listener stopped".into()); };
                if task.as_ref().is_some_and(|task| task.is_finished()) {
                    task = None;
                    tx = None;
                }
                if let Some(call) = offer(&payload, &panel, bind, OffsetDateTime::now_utc())
                    && newest.is_none_or(|seen| call.called > seen)
                {
                    newest = Some(call.called);
                    println!("Ufanet talkback: fresh SIP offer received");
                    if let Some(port) = doorbell_relay {
                        let reference = reference.to_owned();
                        tokio::spawn(async move {
                            let sent = timeout(Duration::from_secs(3), signal_doorbell(port, reference, call.called)).await;
                            if !matches!(sent, Ok(Ok(()))) {
                                eprintln!("Ufanet push doorbell relay unavailable; waiting for call history");
                            }
                        });
                    }
                    if task.is_none() {
                        pending = Some((call.account, Instant::now() + call.remaining));
                    }
                }
            }
            received = socket.recv(&mut packet) => {
                let length = received?;
                if length == 0 || length > 4096 || length % 2 != 0 {
                    continue;
                }
                let pcm = &packet[..length];
                let now = Instant::now();
                if last_pcm.is_none_or(|reported| now.duration_since(reported) >= Duration::from_secs(15)) {
                    last_pcm = Some(now);
                    println!("Ufanet talkback: microphone PCM received");
                }
                if pending.as_ref().is_some_and(|(_, until)| *until <= now) {
                    pending = None;
                }
                if pending.is_some() && has_voice(pcm) {
                    let (account, _) = pending.take().expect("pending SIP call");
                    let mut first = [0; PCM_BYTES];
                    let count = pcm.len().min(PCM_BYTES);
                    first[..count].copy_from_slice(&pcm[..count]);
                    let (sender, audio) = mpsc::channel(4);
                    tx = Some(sender);
                    partial.clear();
                    partial.extend_from_slice(&pcm[count..]);
                    task = Some(tokio::spawn(async move {
                        if !matches!(timeout(Duration::from_secs(90), sip(account, first, audio)).await, Ok(Ok(()))) {
                            eprintln!("Ufanet talkback: SIP media session stopped");
                        }
                    }));
                } else if tx.is_some() {
                    partial.extend_from_slice(pcm);
                }
                if let Some(sender) = &tx {
                    let complete = partial.len() / PCM_BYTES * PCM_BYTES;
                    for frame in partial[..complete].chunks_exact(PCM_BYTES) {
                        let _ = sender.try_send(frame.try_into()?);
                    }
                    partial.drain(..complete);
                    if sender.is_closed() {
                        tx = None;
                        task = None;
                        partial.clear();
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_only_fresh_offers_for_the_configured_panel() {
        let now = OffsetDateTime::parse("2026-01-01T10:00:20+05:00", &Rfc3339).unwrap();
        let bind = Ipv4Addr::new(192, 168, 1, 1);
        let mut message = serde_json::json!({"data": {
            "reason":"sip", "skud_id":123, "time":"2026-01-01T10:00:10+05:00",
            "server":"sip:door.ufanet.ru:5060", "username":"fixture", "password":"fixture"
        }});
        let read = |value: &Value| offer(&serde_json::to_vec(value).unwrap(), "123", bind, now);
        let matched = read(&message).unwrap();
        assert_eq!(matched.remaining, Duration::from_secs(15));
        assert_eq!(matched.account.server, "door.ufanet.ru:5060");
        message["data"]["skud_id"] = 456.into();
        assert!(read(&message).is_none());
        message["data"]["skud_id"] = 123.into();
        message["data"]["time"] = "2026-01-01T09:59:00+05:00".into();
        assert!(read(&message).is_none());
        assert!(!allowed_server("127.0.0.1:5060"));
        assert!(!allowed_server("10.0.0.10:5060"));
        assert!(!allowed_server("ufanet.ru.example.org"));
        assert!(!has_voice(&[0; PCM_BYTES]));
        assert!(has_voice(&i16::MIN.to_le_bytes()));
    }
}
