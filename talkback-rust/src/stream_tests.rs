use super::*;
use rcgen::{CertifiedKey, generate_simple_self_signed};
use rustls::pki_types::PrivatePkcs8KeyDer;
use sha2::{Digest, Sha256};
use std::sync::Arc;
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    net::{TcpListener, UdpSocket},
};
use tokio_rustls::TlsAcceptor;

struct SipMessage {
    line: String,
    headers: Vec<(String, String)>,
}

impl SipMessage {
    fn get(&self, key: &str) -> &str {
        self.headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(key))
            .map(|(_, value)| value.as_str())
            .unwrap_or("")
    }

    fn response(&self, status: &str, extra: &str) -> String {
        let mut to = self.get("To").to_owned();
        if !to.contains(";tag=") {
            to.push_str(";tag=fixture");
        }
        format!(
            "SIP/2.0 {status}\r\nVia: {}\r\nFrom: {}\r\nTo: {to}\r\nCall-ID: {}\r\nCSeq: {}\r\n{extra}Content-Length: 0\r\n\r\n",
            self.get("Via"),
            self.get("From"),
            self.get("Call-ID"),
            self.get("CSeq"),
        )
    }
}

async fn message(input: &mut BufReader<impl AsyncRead + Unpin>) -> SipMessage {
    let mut line = String::new();
    loop {
        assert_ne!(
            input.read_line(&mut line).await.unwrap(),
            0,
            "SIP stream closed"
        );
        if !line.trim().is_empty() {
            break;
        }
        line.clear();
    }
    let mut headers = Vec::new();
    loop {
        let mut header = String::new();
        assert_ne!(
            input.read_line(&mut header).await.unwrap(),
            0,
            "missing SIP headers"
        );
        if header.trim().is_empty() {
            break;
        }
        let (name, value) = header.trim().split_once(':').unwrap();
        headers.push((name.to_owned(), value.trim().to_owned()));
    }
    let packet = SipMessage { line, headers };
    let length = packet.get("Content-Length").parse::<usize>().unwrap();
    input.read_exact(&mut vec![0; length]).await.unwrap();
    packet
}

async fn expect(input: &mut BufReader<impl AsyncRead + Unpin>, prefix: &str) -> SipMessage {
    for _ in 0..4 {
        let packet = message(input).await;
        if packet.line.starts_with(prefix) {
            return packet;
        }
    }
    panic!("SIP message expected: {prefix}");
}

async fn serve_call(
    stream: impl AsyncRead + AsyncWrite + Unpin,
    peer: SocketAddr,
    listener: SocketAddr,
    transport: &str,
    voice: mpsc::Sender<Frame>,
) {
    let (read, mut write) = tokio::io::split(stream);
    let mut input = BufReader::new(read);
    let register = expect(&mut input, "REGISTER ").await;
    assert!(
        register
            .get("Via")
            .starts_with(&format!("SIP/2.0/{transport} {peer}"))
    );
    assert!(register.get("Contact").contains(&peer.to_string()));
    let challenge = register.response(
        "401 Unauthorized",
        "WWW-Authenticate: Digest realm=\"fixture\", nonce=\"nonce-fixture\", algorithm=MD5, qop=\"auth\"\r\n",
    );
    write.write_all(challenge.as_bytes()).await.unwrap();
    write.flush().await.unwrap();
    let register = expect(&mut input, "REGISTER ").await;
    assert!(register.get("Authorization").contains("fixture"));
    let registered = register.response(
        "200 OK",
        &format!(
            "Contact: {};expires=45\r\nExpires: 45\r\n",
            register.get("Contact"),
        ),
    );
    write.write_all(registered.as_bytes()).await.unwrap();

    let rtp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let common = format!(
        "From: <sip:panel@{listener}>;tag=panel\r\nCall-ID: stream-fixture\r\nMax-Forwards: 70\r\n",
    );
    let target = format!("sip:fixture@{peer}");
    let sdp = format!(
        "v=0\r\no=fixture 1 1 IN IP4 127.0.0.1\r\ns=fixture\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio {} RTP/AVP 8\r\na=rtpmap:8 PCMA/8000\r\na=sendrecv\r\n",
        rtp.local_addr().unwrap().port(),
    );
    let invite = format!(
        "INVITE {target} SIP/2.0\r\nVia: SIP/2.0/{transport} {listener};branch=z9hG4bK1\r\nTo: <{target}>\r\n{common}CSeq: 1 INVITE\r\nContact: <sip:panel@{listener}>\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{sdp}",
        sdp.len(),
    );
    for chunk in invite.as_bytes().chunks(47) {
        write.write_all(chunk).await.unwrap();
    }
    write.flush().await.unwrap();
    expect(&mut input, "SIP/2.0 180").await;
    assert!(
        time::timeout(Duration::from_millis(120), input.fill_buf())
            .await
            .is_err(),
        "SIP answered before voice",
    );
    let mut frame = [0; FRAME_BYTES];
    for sample in frame.chunks_exact_mut(2) {
        sample.copy_from_slice(&3000i16.to_le_bytes());
    }
    voice.send(frame).await.unwrap();
    let accepted = expect(&mut input, "SIP/2.0 200").await;
    let contact = accepted.get("Contact").trim_matches(['<', '>']);
    let ack = format!(
        "ACK {contact} SIP/2.0\r\nVia: SIP/2.0/{transport} {listener};branch=z9hG4bK2\r\nTo: {}\r\n{common}CSeq: 1 ACK\r\nContent-Length: 0\r\n\r\n",
        accepted.get("To"),
    );
    write.write_all(ack.as_bytes()).await.unwrap();
    write.flush().await.unwrap();
    let mut packet = [0; 512];
    let (size, source) = rtp.recv_from(&mut packet).await.unwrap();
    assert_eq!(source.ip(), peer.ip());
    assert_eq!(size, 172);
    assert_eq!(packet[1] & 0x7f, 8);
    assert_eq!(&packet[12..size], &[0x92; 160]);
    drop(voice);
    let bye = expect(&mut input, "BYE ").await;
    write
        .write_all(bye.response("200 OK", "").as_bytes())
        .await
        .unwrap();
    write.flush().await.unwrap();
}

async fn test_stream(transport: Transport) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut account = Input {
        server: format!("localhost:{}", address.port()),
        transport: if transport == Transport::Tls {
            "tls"
        } else {
            "tcp"
        }
        .into(),
        bind: Ipv4Addr::LOCALHOST,
        username: "fixture".into(),
        password: "fixture-key".into(),
    }
    .account()
    .unwrap()
    .0;
    let tls = if transport == Transport::Tls {
        let CertifiedKey { cert, signing_key } =
            generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
        account.tls_policy = TlsPolicy::Pinned {
            sha256: Sha256::digest(cert.der()).into(),
        };
        let provider = rustls::crypto::ring::default_provider();
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.der().clone()],
                PrivatePkcs8KeyDer::from(signing_key.serialize_der()).into(),
            )
            .unwrap();
        Some(TlsAcceptor::from(Arc::new(config)))
    } else {
        None
    };
    let (send, frames) = mpsc::channel(2);
    let server = async {
        let (stream, peer) = listener.accept().await.unwrap();
        assert_eq!(peer.ip(), Ipv4Addr::LOCALHOST);
        if let Some(tls) = tls {
            let stream = tls.accept(stream).await.unwrap();
            assert_eq!(stream.get_ref().1.server_name(), Some("localhost"));
            serve_call(stream, peer, address, "TLS", send).await;
        } else {
            serve_call(stream, peer, address, "TCP", send).await;
        }
    };
    let client = run(
        account,
        Ipv4Addr::LOCALHOST.into(),
        frames,
        CancellationToken::new(),
    );
    let (_, outcome) = time::timeout(Duration::from_secs(8), async {
        tokio::join!(server, client)
    })
    .await
    .expect("SIP stream fixture timed out");
    outcome.unwrap();
}

#[tokio::test]
async fn answers_tcp_on_the_registered_connection() {
    test_stream(Transport::Tcp).await;
}

#[tokio::test]
async fn answers_tls_with_certificate_validation_and_domain_sni() {
    test_stream(Transport::Tls).await;
}
