//! TLS through rustls
//! What: wss:// Fulcrum servers and https:// nodes connect through rustls
//! (the aws-lc-rs provider, already in the build for the ASIC device
//! library), checked by the operating system's verifier: the system's
//! certificates, including a CA the miner installed (Start9's, for one).
//! Why: native-tls linked the system's OpenSSL on Linux, so a binary built
//! on a new Linux would not start on an old one (HiveOS is Ubuntu 20.04).
//! Look here if: a wss:// server or https:// node fails its TLS handshake.

use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tungstenite::client::IntoClientRequest;
use tungstenite::handshake::client::Response;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Connector, WebSocket};

/// The client configuration every TLS connection uses, built once.
pub fn client_config() -> Result<Arc<rustls::ClientConfig>, String> {
    static CONFIG: OnceLock<Result<Arc<rustls::ClientConfig>, String>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            use rustls_platform_verifier::BuilderVerifierExt;
            let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
            let builder = rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .map_err(|error| format!("tls setup: {error}"))?
                .with_platform_verifier()
                .map_err(|error| format!("tls setup: {error}"))?;
            Ok(Arc::new(builder.with_no_client_auth()))
        })
        .clone()
}

/// A TLS stream to `host` over `stream`, with its handshake done.
/// Over any stream, so a P2Pool preparation's handshake keeps
/// its request's deadline.
pub fn connect<S: std::io::Read + std::io::Write>(
    host: &str,
    stream: S,
) -> Result<rustls::StreamOwned<rustls::ClientConnection, S>, String> {
    let name = rustls::pki_types::ServerName::try_from(host.to_owned())
        .map_err(|_| format!("tls: {host} is not a server name"))?;
    let connection = rustls::ClientConnection::new(client_config()?, name)
        .map_err(|error| format!("tls setup: {error}"))?;
    let mut tls = rustls::StreamOwned::new(connection, stream);
    while tls.conn.is_handshaking() {
        tls.conn
            .complete_io(&mut tls.sock)
            .map_err(|error| format!("tls handshake: {error}"))?;
    }
    Ok(tls)
}

// Node certificates
// What: a node's TLS connection takes the certificates it may show by their
// SHA-256 (`pins`). With `only_pins`, the node URL pinned its certificate
// (`#cert-sha256=`) and nothing else is accepted, the name included, as the
// pin is stronger than a name. Without it, a pinned certificate is accepted
// (bchd's own rpc.cert read from this computer) and any other goes through
// the system's check as before. The handshake's signature is always
// checked against the certificate.
// Why: bchd makes its own certificate rather than buy one, so the system's
// check refused every bchd node, and a fingerprint the miner saw and
// accepted is how SSH and Start9 handle the same case.
// Look here if: a bchd node's TLS handshake fails, or an https:// node with
// a pinned certificate stops connecting after it renewed its certificate.
#[derive(Debug)]
struct NodeCertificates {
    pins: Vec<[u8; 32]>,
    only_pins: bool,
    system: Arc<dyn rustls::client::danger::ServerCertVerifier>,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

/// A certificate's SHA-256, as a node URL pins it.
pub fn certificate_sha256(der: &[u8]) -> [u8; 32] {
    use sha2::Digest;
    sha2::Sha256::digest(der).into()
}

impl rustls::client::danger::ServerCertVerifier for NodeCertificates {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        intermediates: &[rustls::pki_types::CertificateDer<'_>],
        server_name: &rustls::pki_types::ServerName<'_>,
        ocsp_response: &[u8],
        now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        if self.pins.contains(&certificate_sha256(end_entity)) {
            return Ok(rustls::client::danger::ServerCertVerified::assertion());
        }
        if self.only_pins {
            return Err(rustls::Error::General(format!(
                "the node's certificate is not the pinned one (it shows SHA-256 {})",
                hex::encode(certificate_sha256(end_entity))
            )));
        }
        self.system
            .verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// The TLS configuration for a node: see `NodeCertificates`. `h2` asks for
/// HTTP/2, which gRPC needs.
pub fn node_client_config(
    pins: Vec<[u8; 32]>,
    only_pins: bool,
    h2: bool,
) -> Result<Arc<rustls::ClientConfig>, String> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let system = Arc::new(
        rustls_platform_verifier::Verifier::new(provider.clone())
            .map_err(|error| format!("tls setup: {error}"))?,
    );
    let verifier = Arc::new(NodeCertificates {
        pins,
        only_pins,
        system,
        provider: provider.clone(),
    });
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|error| format!("tls setup: {error}"))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    if h2 {
        config.alpn_protocols = vec![b"h2".to_vec()];
    }
    Ok(Arc::new(config))
}

/// A TLS stream to a node at `host` over `stream`, with its handshake
/// done, checked by `config` (`node_client_config`). An IP address is a
/// fine name here, as bchd's certificate lists its addresses.
pub fn connect_node<S: std::io::Read + std::io::Write>(
    host: &str,
    stream: S,
    config: Arc<rustls::ClientConfig>,
) -> Result<rustls::StreamOwned<rustls::ClientConnection, S>, String> {
    let name = rustls::pki_types::ServerName::try_from(host.to_owned())
        .map_err(|_| format!("tls: {host} is not a server name"))?;
    let connection = rustls::ClientConnection::new(config, name)
        .map_err(|error| format!("tls setup: {error}"))?;
    let mut tls = rustls::StreamOwned::new(connection, stream);
    while tls.conn.is_handshaking() {
        tls.conn
            .complete_io(&mut tls.sock)
            .map_err(|error| format!("tls handshake: {error}"))?;
    }
    Ok(tls)
}

/// The certificate a TLS server at `host:port` shows, without trusting
/// it: for the miner to read its fingerprint before pinning it.
pub fn peek_certificate(host: &str, port: u16, timeout: Duration) -> Result<Vec<u8>, String> {
    #[derive(Debug)]
    struct Capture(
        std::sync::Mutex<Option<Vec<u8>>>,
        Arc<rustls::crypto::CryptoProvider>,
    );
    impl rustls::client::danger::ServerCertVerifier for Capture {
        fn verify_server_cert(
            &self,
            end_entity: &rustls::pki_types::CertificateDer<'_>,
            _: &[rustls::pki_types::CertificateDer<'_>],
            _: &rustls::pki_types::ServerName<'_>,
            _: &[u8],
            _: rustls::pki_types::UnixTime,
        ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
            *self
                .0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(end_entity.to_vec());
            // Stop here: nothing is sent to a server not yet trusted.
            Err(rustls::Error::General("certificate read".into()))
        }
        fn verify_tls12_signature(
            &self,
            _: &[u8],
            _: &rustls::pki_types::CertificateDer<'_>,
            _: &rustls::DigitallySignedStruct,
        ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
            Err(rustls::Error::General("certificate read".into()))
        }
        fn verify_tls13_signature(
            &self,
            _: &[u8],
            _: &rustls::pki_types::CertificateDer<'_>,
            _: &rustls::DigitallySignedStruct,
        ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
            Err(rustls::Error::General("certificate read".into()))
        }
        fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
            self.1.signature_verification_algorithms.supported_schemes()
        }
    }
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let capture = Arc::new(Capture(std::sync::Mutex::new(None), provider.clone()));
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|error| format!("tls setup: {error}"))?
        .dangerous()
        .with_custom_certificate_verifier(capture.clone())
        .with_no_client_auth();
    struct DeadlineStream {
        sock: TcpStream,
        deadline: std::time::Instant,
    }
    impl DeadlineStream {
        fn remaining(&self) -> std::io::Result<Duration> {
            let remaining = self
                .deadline
                .saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "certificate discovery timed out",
                ));
            }
            Ok(remaining)
        }
    }
    impl std::io::Read for DeadlineStream {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let remaining = self.remaining()?;
            self.sock.set_read_timeout(Some(remaining))?;
            self.sock.read(buf)
        }
    }
    impl std::io::Write for DeadlineStream {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let remaining = self.remaining()?;
            self.sock.set_write_timeout(Some(remaining))?;
            self.sock.write(buf)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            let remaining = self.remaining()?;
            self.sock.set_write_timeout(Some(remaining))?;
            self.sock.flush()
        }
    }

    let deadline = std::time::Instant::now() + timeout;
    let mut connected = None;
    for address in (host, port)
        .to_socket_addrs()
        .map_err(|error| format!("connect: {error}"))?
    {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        if let Ok(stream) = TcpStream::connect_timeout(&address, remaining) {
            connected = Some(stream);
            break;
        }
    }
    let stream = connected.ok_or_else(|| format!("connect: nothing answers at {host}:{port}"))?;
    let name = rustls::pki_types::ServerName::try_from(host.to_owned())
        .map_err(|_| format!("tls: {host} is not a server name"))?;
    let connection = rustls::ClientConnection::new(Arc::new(config), name)
        .map_err(|error| format!("tls setup: {error}"))?;
    let mut tls = rustls::StreamOwned::new(
        connection,
        DeadlineStream {
            sock: stream,
            deadline,
        },
    );
    while tls.conn.is_handshaking() {
        if tls.conn.complete_io(&mut tls.sock).is_err() {
            break;
        }
    }
    let certificate = capture
        .0
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take();
    certificate.ok_or_else(|| format!("{host}:{port} did not show a TLS certificate"))
}

/// A WebSocket to `url` (ws:// or wss://), with a 10 s connect to each of
/// its addresses in turn.
pub fn websocket(url: &str) -> Result<(WebSocket<MaybeTlsStream<TcpStream>>, Response), String> {
    let request = url
        .into_client_request()
        .map_err(|error| format!("connect: {error}"))?;
    let uri = request.uri();
    let secure = uri.scheme_str() == Some("wss");
    let host = uri
        .host()
        .ok_or("connect: the URL has no host")?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_owned();
    let port = uri.port_u16().unwrap_or(if secure { 443 } else { 80 });
    let stream = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|error| format!("connect: {error}"))?
        .find_map(|address| TcpStream::connect_timeout(&address, Duration::from_secs(10)).ok())
        .ok_or_else(|| format!("connect: nothing answers at {host}:{port}"))?;
    let _ = stream.set_nodelay(true);
    let connector = if secure {
        Connector::Rustls(client_config()?)
    } else {
        Connector::Plain
    };
    tungstenite::client_tls_with_config(request, stream, None, Some(connector))
        .map_err(|error| format!("connect: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    // What: the TLS configuration builds (the provider and the system's
    // verifier), once, and a name that is not a server name is refused
    // before any connection.
    // Look here if: client_config or connect changes.
    #[test]
    fn the_tls_configuration_builds_once() {
        let first = client_config().unwrap();
        let second = client_config().unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let error = connect("not a name", stream).unwrap_err();
        assert!(error.contains("is not a server name"), "{error}");
    }

    // What: a node's certificate is accepted by its pin alone; with
    // `only_pins` any other is refused with its fingerprint and never shown
    // to the system's check; without it any other goes to the system's check.
    // Why: a pinned bchd must not fall back to a weaker check, and a pinned
    // local rpc.cert must not stop CA-signed nodes from working.
    // Look here if: NodeCertificates changes.
    #[test]
    fn node_certificates_are_pinned_or_checked_by_the_system() {
        use rustls::client::danger::{
            HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
        };
        use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
        use std::sync::atomic::{AtomicBool, Ordering};

        #[derive(Debug, Default)]
        struct System(AtomicBool);
        impl ServerCertVerifier for System {
            fn verify_server_cert(
                &self,
                _: &CertificateDer<'_>,
                _: &[CertificateDer<'_>],
                _: &ServerName<'_>,
                _: &[u8],
                _: UnixTime,
            ) -> Result<ServerCertVerified, rustls::Error> {
                self.0.store(true, Ordering::SeqCst);
                Ok(ServerCertVerified::assertion())
            }
            fn verify_tls12_signature(
                &self,
                _: &[u8],
                _: &CertificateDer<'_>,
                _: &rustls::DigitallySignedStruct,
            ) -> Result<HandshakeSignatureValid, rustls::Error> {
                unreachable!()
            }
            fn verify_tls13_signature(
                &self,
                _: &[u8],
                _: &CertificateDer<'_>,
                _: &rustls::DigitallySignedStruct,
            ) -> Result<HandshakeSignatureValid, rustls::Error> {
                unreachable!()
            }
            fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
                Vec::new()
            }
        }

        let pinned = CertificateDer::from(vec![1u8, 2, 3]);
        let other = CertificateDer::from(vec![1u8, 2, 4]);
        let verifier = |only_pins: bool| {
            let system = Arc::new(System::default());
            let verifier = NodeCertificates {
                pins: vec![certificate_sha256(&pinned)],
                only_pins,
                system: system.clone(),
                provider: Arc::new(rustls::crypto::aws_lc_rs::default_provider()),
            };
            (verifier, system)
        };
        let name = ServerName::try_from("127.0.0.1").unwrap();
        let check = |verifier: &NodeCertificates, certificate: &CertificateDer<'_>| {
            verifier.verify_server_cert(certificate, &[], &name, &[], UnixTime::now())
        };

        for only_pins in [true, false] {
            let (pins, system) = verifier(only_pins);
            assert!(check(&pins, &pinned).is_ok());
            assert!(!system.0.load(Ordering::SeqCst));
        }
        let (strict, system) = verifier(true);
        let error = check(&strict, &other).unwrap_err().to_string();
        assert!(
            error.contains(&hex::encode(certificate_sha256(&other))),
            "{error}"
        );
        assert!(!system.0.load(Ordering::SeqCst));
        let (open, system) = verifier(false);
        assert!(check(&open, &other).is_ok());
        assert!(system.0.load(Ordering::SeqCst));
    }

    #[test]
    fn peek_certificate_enforces_one_absolute_deadline_across_fragmented_reads() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        // A slow peer that sends a valid TLS record header, then trickles one
        // payload byte every 40 ms so every individual read finishes well
        // inside the 150 ms budget while the whole handshake exceeds it.
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut hello = [0u8; 512];
            let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
            let _ = stream.read(&mut hello);
            // Handshake record (0x16), TLS 1.2 (0x03 0x03), length 200 bytes.
            if stream.write_all(&[0x16, 0x03, 0x03, 0x00, 200]).is_err() {
                return;
            }
            for _ in 0..25 {
                std::thread::sleep(Duration::from_millis(40));
                if stream.write_all(&[0x02]).is_err() {
                    break;
                }
            }
        });
        let started = std::time::Instant::now();
        let result = peek_certificate("127.0.0.1", port, Duration::from_millis(150));
        let elapsed = started.elapsed();
        assert!(
            result.is_err(),
            "expected fragmented handshake to fail at the single deadline"
        );
        assert!(
            elapsed < Duration::from_millis(600),
            "fragmented handshake exceeded single deadline: {elapsed:?}"
        );
        let _ = server.join();
    }

    // What: the built-in Fulcrum servers of each network answer over rustls
    // with the system's verifier (their certificates are accepted).
    // Look here if: wss:// servers stop connecting after a TLS change.
    #[test]
    #[ignore = "reaches the built-in Fulcrum servers over the internet"]
    fn the_built_in_fulcrum_servers_answer_over_rustls() {
        use crate::config::{MiningNetwork, MiningToken};
        for (network, servers) in [
            (
                MiningNetwork::Mainnet,
                crate::protocol::FULCRUM_WSS_BOOTSTRAP,
            ),
            (
                MiningNetwork::Chipnet,
                crate::protocol::CHIPNET_FULCRUM_WSS_BOOTSTRAP,
            ),
        ] {
            let deployment = MiningToken::Photon.photon_deployment(network);
            let answered: Vec<&str> = servers
                .iter()
                .copied()
                .filter(|url| {
                    let result = crate::electrum::ElectrumSession::connect_failover_for_deployment(
                        &[(*url).to_owned()],
                        deployment,
                    );
                    match &result {
                        Ok(_) => eprintln!("{url}: ok"),
                        Err(error) => eprintln!("{url}: {}", error.lines().last().unwrap_or("")),
                    }
                    result.is_ok()
                })
                .collect();
            assert!(!answered.is_empty(), "no {network:?} server answered");
        }
    }
}
