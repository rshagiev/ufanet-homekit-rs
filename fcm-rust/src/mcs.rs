// Wire fields used here follow Chromium's google_apis/gcm/protocol/mcs.proto.
use prost::Message;
use rustls::{ClientConfig, RootCertStore, pki_types::ServerName};
use std::{io, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
    time::timeout,
};
use tokio_rustls::{TlsConnector, client::TlsStream};

const HOST: &str = "mtalk.google.com";
const VERSION: u8 = 41;
const LOGIN: u8 = 2;
const LOGIN_RESPONSE: u8 = 3;
const CLOSE: u8 = 4;
const PING: u8 = 0;
const PONG: u8 = 1;
const IQ: u8 = 7;
const DATA: u8 = 8;
const MAX_MESSAGE: usize = 256 * 1024;
const IDLE: Duration = Duration::from_secs(20);
const ACK_WAIT: Duration = Duration::from_secs(10);

#[derive(Message)]
struct Login {
    #[prost(string, required, tag = "1")]
    id: String,
    #[prost(string, required, tag = "2")]
    domain: String,
    #[prost(string, required, tag = "3")]
    user: String,
    #[prost(string, required, tag = "4")]
    resource: String,
    #[prost(string, required, tag = "5")]
    auth_token: String,
    #[prost(string, optional, tag = "6")]
    device_id: Option<String>,
    #[prost(message, repeated, tag = "8")]
    setting: Vec<Setting>,
    #[prost(string, repeated, tag = "10")]
    received_persistent_id: Vec<String>,
    #[prost(bool, optional, tag = "12")]
    adaptive_heartbeat: Option<bool>,
    #[prost(message, optional, tag = "13")]
    heartbeat_stat: Option<HeartbeatStat>,
    #[prost(bool, optional, tag = "14")]
    use_rmq2: Option<bool>,
    #[prost(int32, optional, tag = "16")]
    auth_service: Option<i32>,
    #[prost(int32, optional, tag = "17")]
    network_type: Option<i32>,
}

#[derive(Message)]
struct Setting {
    #[prost(string, required, tag = "1")]
    name: String,
    #[prost(string, required, tag = "2")]
    value: String,
}

#[derive(Message)]
struct HeartbeatStat {
    #[prost(string, required, tag = "1")]
    ip: String,
    #[prost(bool, required, tag = "2")]
    timeout: bool,
    #[prost(int32, required, tag = "3")]
    interval_ms: i32,
}

#[derive(Message)]
struct LoginResponse {
    #[prost(message, optional, tag = "3")]
    error: Option<LoginError>,
}

#[derive(Message)]
struct LoginError {
    #[prost(int32, required, tag = "1")]
    code: i32,
}

#[derive(Message)]
struct Heartbeat {
    #[prost(int32, optional, tag = "2")]
    last_received: Option<i32>,
}

#[derive(Message)]
struct Iq {
    #[prost(int32, required, tag = "2")]
    message_type: i32,
    #[prost(string, required, tag = "3")]
    id: String,
    #[prost(message, optional, tag = "7")]
    extension: Option<Extension>,
}

#[derive(Message)]
struct Extension {
    #[prost(int32, required, tag = "1")]
    id: i32,
    #[prost(bytes, required, tag = "2")]
    data: Vec<u8>,
}

#[derive(Message)]
struct SelectiveAck {
    #[prost(string, repeated, tag = "1")]
    ids: Vec<String>,
}

#[derive(Message)]
pub struct Push {
    #[prost(message, repeated, tag = "7")]
    app_data: Vec<AppData>,
    #[prost(string, optional, tag = "9")]
    pub persistent_id: Option<String>,
    #[prost(bytes, optional, tag = "21")]
    pub payload: Option<Vec<u8>>,
}

#[derive(Message)]
struct AppData {
    #[prost(string, required, tag = "1")]
    key: String,
    #[prost(string, required, tag = "2")]
    value: String,
}

impl Push {
    pub fn header(&self, key: &str) -> Option<&str> {
        self.app_data
            .iter()
            .find(|datum| datum.key == key)
            .map(|datum| datum.value.as_str())
    }

    #[cfg(test)]
    pub fn fixture(id: &str, headers: &[(&str, &str)], data: Vec<u8>) -> Self {
        Self {
            persistent_id: Some(id.into()),
            app_data: headers
                .iter()
                .map(|(key, value)| AppData {
                    key: (*key).into(),
                    value: (*value).into(),
                })
                .collect(),
            payload: Some(data),
        }
    }
}

async fn write_message(
    output: &mut (impl AsyncWrite + Unpin),
    tag: u8,
    body: impl Message,
    version: bool,
) -> io::Result<()> {
    let mut frame = Vec::new();
    if version {
        frame.push(VERSION);
    }
    frame.push(tag);
    body.encode_length_delimited(&mut frame)
        .expect("a Vec can grow");
    output.write_all(&frame).await?;
    output.flush().await
}

async fn read_message(input: &mut (impl AsyncRead + Unpin)) -> io::Result<(u8, Vec<u8>)> {
    let tag = input.read_u8().await?;
    let mut length = 0;
    for shift in [0, 7, 14] {
        let byte = input.read_u8().await?;
        length |= usize::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 && length <= MAX_MESSAGE {
            let mut body = vec![0; length];
            input.read_exact(&mut body).await?;
            return Ok((tag, body));
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid MCS frame length",
    ))
}

pub struct Connection<T> {
    stream: T,
    received: i32,
}

impl Connection<TlsStream<TcpStream>> {
    pub async fn connect(
        numeric_id: u64,
        token: &str,
        chrome: &str,
        received: Vec<String>,
    ) -> io::Result<Self> {
        let roots = RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        };
        let client = ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let mut stream = TlsConnector::from(Arc::new(client))
            .connect(
                ServerName::try_from(HOST).expect("constant DNS name"),
                TcpStream::connect((HOST, 5228)).await?,
            )
            .await?;
        login(&mut stream, numeric_id, token, chrome, received).await?;
        Ok(Self {
            stream,
            received: 1,
        })
    }
}

async fn login(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    numeric_id: u64,
    token: &str,
    chrome: &str,
    received: Vec<String>,
) -> io::Result<()> {
    let id = numeric_id.to_string();
    let login = Login {
        id: chrome.to_owned(),
        domain: "mcs.android.com".into(),
        user: id.clone(),
        resource: id,
        auth_token: token.to_owned(),
        device_id: Some(format!("android-{numeric_id:x}")),
        setting: vec![Setting {
            name: "new_vc".into(),
            value: "1".into(),
        }],
        received_persistent_id: received,
        adaptive_heartbeat: Some(false),
        heartbeat_stat: Some(HeartbeatStat {
            ip: String::new(),
            timeout: true,
            interval_ms: 10_000,
        }),
        use_rmq2: Some(true),
        auth_service: Some(2),
        network_type: Some(1),
    };
    write_message(stream, LOGIN, login, true).await?;
    let version = stream.read_u8().await?;
    let (tag, body) = read_message(stream).await?;
    if (version < VERSION && version != 38) || tag != LOGIN_RESPONSE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unexpected MCS login response",
        ));
    }
    if LoginResponse::decode(body.as_slice())?.error.is_some() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "MCS login rejected",
        ));
    }
    Ok(())
}

impl<T: AsyncRead + AsyncWrite + Unpin> Connection<T> {
    pub async fn next_push(&mut self) -> io::Result<Push> {
        let (mut input, mut output) = tokio::io::split(&mut self.stream);
        loop {
            let frame = read_message(&mut input);
            tokio::pin!(frame);
            let (tag, body) = match timeout(IDLE, &mut frame).await {
                Ok(frame) => frame?,
                Err(_) => {
                    timeout(
                        ACK_WAIT,
                        write_message(
                            &mut output,
                            PING,
                            Heartbeat {
                                last_received: Some(self.received),
                            },
                            false,
                        ),
                    )
                    .await??;
                    timeout(ACK_WAIT, &mut frame).await??
                }
            };
            self.received = self.received.saturating_add(1);
            match tag {
                DATA => return Ok(Push::decode(body.as_slice())?),
                PING => {
                    timeout(
                        ACK_WAIT,
                        write_message(
                            &mut output,
                            PONG,
                            Heartbeat {
                                last_received: Some(self.received),
                            },
                            false,
                        ),
                    )
                    .await??
                }
                CLOSE => {
                    return Err(io::Error::new(
                        io::ErrorKind::ConnectionReset,
                        "MCS closed the session",
                    ));
                }
                _ => (),
            }
        }
    }

    pub async fn ack(&mut self, id: &str) -> io::Result<()> {
        let ack = SelectiveAck {
            ids: vec![id.to_owned()],
        };
        let iq = Iq {
            message_type: 1,
            id: String::new(),
            extension: Some(Extension {
                id: 12,
                data: ack.encode_to_vec(),
            }),
        };
        timeout(ACK_WAIT, write_message(&mut self.stream, IQ, iq, false)).await?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn authenticates_and_acknowledges_a_fragmented_push() {
        let (mut client, mut server) = tokio::io::duplex(1024);
        let server = async {
            assert_eq!(server.read_u8().await.unwrap(), VERSION);
            let (tag, bytes) = read_message(&mut server).await.unwrap();
            assert_eq!(tag, LOGIN);
            let login = Login::decode(bytes.as_slice()).unwrap();
            assert_eq!(login.device_id.as_deref(), Some("android-ff"));
            assert_eq!(login.user, "255");
            assert_eq!(login.auth_token, "test-token");
            write_message(
                &mut server,
                LOGIN_RESPONSE,
                LoginResponse { error: None },
                true,
            )
            .await
            .unwrap();
            write_message(
                &mut server,
                PING,
                Heartbeat {
                    last_received: None,
                },
                false,
            )
            .await
            .unwrap();
            assert_eq!(read_message(&mut server).await.unwrap().0, PONG);
            let push = Push::fixture("fixture-1", &[], vec![0; 300]);
            let mut frame = vec![DATA];
            push.encode_length_delimited(&mut frame).unwrap();
            for part in frame.chunks(13) {
                server.write_all(part).await.unwrap();
                tokio::task::yield_now().await;
            }
            let (tag, bytes) = read_message(&mut server).await.unwrap();
            assert_eq!(tag, IQ);
            let ext = Iq::decode(bytes.as_slice()).unwrap().extension.unwrap();
            assert_eq!(ext.id, 12);
            assert_eq!(
                SelectiveAck::decode(ext.data.as_slice()).unwrap().ids,
                ["fixture-1"]
            );
        };
        let client = async {
            login(&mut client, 255, "test-token", "test", Vec::new())
                .await
                .unwrap();
            let mut stream = Connection {
                stream: client,
                received: 1,
            };
            let push = stream.next_push().await.unwrap();
            assert_eq!(push.payload.unwrap().len(), 300);
            stream
                .ack(push.persistent_id.as_deref().unwrap())
                .await
                .unwrap();
        };
        tokio::join!(server, client);
    }
}
