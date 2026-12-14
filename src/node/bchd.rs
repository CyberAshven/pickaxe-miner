//! bchd on this computer
//! What: for a node on this computer at one of bchd's ports, Pickaxe reads
//! bchd's own files from its home folder: rpc.cert (the certificate bchd
//! made for its JSON-RPC and gRPC, pinned by its SHA-256), and bchd.conf's
//! `rpcuser`/`rpcpass` and `grpcauthtoken`. Values are read for each call,
//! never kept or shown.
//! Why: bchd's TLS certificate is its own, so the system refused it, and
//! bchd has no cookie file: a local bchd needed its certificate trusted and
//! its login typed by hand.
//! Look here if: a bchd node on this computer wants its login or fails its
//! TLS handshake although bchd.conf and rpc.cert are in its home folder.

use std::net::IpAddr;
use std::path::{Path, PathBuf};

/// bchd's JSON-RPC ports: mainnet, its testnets and chipnet, and the
/// chipnet port of the StartOS package.
pub(crate) const RPC_PORTS: [u16; 3] = [8334, 18334, 48334];
/// bchd's gRPC ports, in the same order.
pub(crate) const GRPC_PORTS: [u16; 3] = [8335, 18335, 48335];

/// bchd's home folders (`bchutil.AppDataDir("bchd", false)`).
pub(crate) fn home_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    #[cfg(windows)]
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        dirs.push(PathBuf::from(local).join("Bchd"));
    }
    #[cfg(target_os = "macos")]
    if let Some(home) = std::env::var_os("HOME") {
        dirs.push(PathBuf::from(home).join("Library/Application Support/Bchd"));
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    if let Some(home) = std::env::var_os("HOME") {
        dirs.push(PathBuf::from(home).join(".bchd"));
    }
    dirs
}

pub(crate) fn loopback(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// bchd.conf's settings that Pickaxe uses; never printed.
#[derive(Default)]
struct Conf {
    rpcuser: Option<String>,
    rpcpass: Option<String>,
    grpcauthtoken: Option<String>,
    rpccert: Option<PathBuf>,
    /// Ports named by `rpclisten` and `grpclisten`. Each listener replaces
    /// that transport's defaults, as bchd does, so a named `rpclisten` means
    /// the RPC port is not 8334 any more.
    rpc_ports: Vec<u16>,
    grpc_ports: Vec<u16>,
}

impl Conf {
    /// bchd.conf is an ini file; its options sit under
    /// `[Application Options]` or at the top.
    fn parse(text: &str) -> Self {
        let mut conf = Self::default();
        for line in text.lines() {
            let line = line.split([';', '#']).next().unwrap_or_default().trim();
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let value = value.trim().to_owned();
            if value.is_empty() {
                continue;
            }
            match key.trim().to_ascii_lowercase().as_str() {
                "rpcuser" | "u" => conf.rpcuser = Some(value),
                "rpcpass" | "p" => conf.rpcpass = Some(value),
                "grpcauthtoken" => conf.grpcauthtoken = Some(value),
                "rpccert" => conf.rpccert = Some(PathBuf::from(value)),
                "rpclisten" | "grpclisten" => {
                    if let Some(port) = value
                        .rsplit_once(':')
                        .and_then(|(_, port)| port.parse::<u16>().ok())
                    {
                        if key.trim().eq_ignore_ascii_case("rpclisten") {
                            conf.rpc_ports.push(port);
                        } else {
                            conf.grpc_ports.push(port);
                        }
                    }
                }
                _ => {}
            }
        }
        conf
    }

    fn read(dir: &Path) -> Option<Self> {
        std::fs::read_to_string(dir.join("bchd.conf"))
            .ok()
            .map(|text| Self::parse(&text))
    }

    /// Whether `port` is one of this bchd's listeners. A transport the
    /// configuration names listens only on the ports it names; one it does
    /// not name keeps bchd's defaults. A default port is therefore no
    /// evidence that bchd listens there: anything else on it would receive
    /// bchd's login.
    #[cfg(test)]
    fn serves(&self, port: u16) -> bool {
        self.serves_rpc(port) || self.serves_grpc(port)
    }

    /// Whether `port` is one of its JSON-RPC listeners: the ones it names, or
    /// bchd's defaults when it names none.
    fn serves_rpc(&self, port: u16) -> bool {
        if self.rpc_ports.is_empty() {
            RPC_PORTS.contains(&port)
        } else {
            self.rpc_ports.contains(&port)
        }
    }

    /// Whether `port` is one of its gRPC listeners: the ones it names, or
    /// bchd's defaults when it names none.
    fn serves_grpc(&self, port: u16) -> bool {
        if self.grpc_ports.is_empty() {
            GRPC_PORTS.contains(&port)
        } else {
            self.grpc_ports.contains(&port)
        }
    }

    /// The ports it names for one transport, each counted once: a `rpclisten`
    /// per address (`127.0.0.1:8334`, `[::1]:8334`) names one port.
    fn distinct_ports(ports: &[u16]) -> Vec<u16> {
        let mut distinct: Vec<u16> = Vec::new();
        for port in ports {
            if !distinct.contains(port) {
                distinct.push(*port);
            }
        }
        distinct
    }
}

/// The local bchd whose files fit a node at `host` matching `matches`, with its folder.
fn local_matching(
    host: &str,
    dirs: &[PathBuf],
    matches: impl Fn(&Conf) -> bool,
) -> Option<(PathBuf, Conf)> {
    if !loopback(host) {
        return None;
    }
    dirs.iter().find_map(|dir| {
        let conf = Conf::read(dir).unwrap_or_default();
        let has_cert = dir.join("rpc.cert").is_file() || conf.rpccert.is_some();
        (has_cert && matches(&conf)).then(|| (dir.clone(), conf))
    })
}

/// The SHA-256 of the PEM certificate named by `conf` or `dir/rpc.cert`.
fn cert_pin(dir: &Path, conf: &Conf) -> Option<[u8; 32]> {
    let path = conf.rpccert.clone().unwrap_or_else(|| dir.join("rpc.cert"));
    let pem = std::fs::read_to_string(path).ok()?;
    let der = pem_certificate(&pem)?;
    Some(crate::tls::certificate_sha256(&der))
}

/// The JSON-RPC login and required local certificate pin bchd.conf gives a
/// bchd JSON-RPC listener at `host:port` on this computer.
pub(crate) fn login_in(host: &str, port: u16, dirs: &[PathBuf]) -> Option<(String, [u8; 32])> {
    let (dir, conf) = local_matching(host, dirs, |conf| conf.serves_rpc(port))?;
    let pin = cert_pin(&dir, &conf)?;
    Some((format!("{}:{}", conf.rpcuser?, conf.rpcpass?), pin))
}

/// The gRPC token and required local certificate pin bchd.conf sets for a bchd
/// gRPC listener at `host:port` on this computer.
#[cfg(feature = "node-grpc")]
pub(crate) fn grpc_token(host: &str, port: u16) -> Option<(String, [u8; 32])> {
    grpc_token_in(host, port, &home_dirs())
}

#[cfg(any(feature = "node-grpc", test))]
fn grpc_token_in(host: &str, port: u16, dirs: &[PathBuf]) -> Option<(String, [u8; 32])> {
    let (dir, conf) = local_matching(host, dirs, |conf| conf.serves_grpc(port))?;
    let pin = cert_pin(&dir, &conf)?;
    Some((conf.grpcauthtoken?, pin))
}

/// The JSON-RPC port of the bchd at `host:grpc_port` on this computer: the
/// one bchd.conf names for it, or bchd's default beside its default gRPC
/// port. `grpc_port` must be one of its gRPC listeners, and neither
/// transport's defaults stand in for a listener the configuration replaces.
/// A configuration that names several distinct ports for a transport names no
/// single node, so it gives none; the same port named for several addresses
/// is one listener.
pub(crate) fn rpc_port(host: &str, grpc_port: u16) -> Option<u16> {
    rpc_port_in(host, grpc_port, &home_dirs())
}

fn rpc_port_in(host: &str, grpc_port: u16, dirs: &[PathBuf]) -> Option<u16> {
    // The question is about a gRPC listener; a JSON-RPC port that happens to
    // be 8335 is another transport's listener and has no port below it.
    let (dir, conf) = local_matching(host, dirs, |conf| conf.serves_grpc(grpc_port))?;
    // bchd's defaults are known only when there is no bchd.conf at all (bchd
    // then runs on its defaults) or it was read and names no listener. A
    // bchd.conf that is there but cannot be read says nothing about the ports,
    // and its certificate alone does not make the port below a gRPC one the
    // JSON-RPC one: the endpoint stays read-only instead.
    if dir.join("bchd.conf").exists() && Conf::read(&dir).is_none() {
        return None;
    }
    let default_rpc = || {
        GRPC_PORTS
            .iter()
            .position(|port| *port == grpc_port)
            .map(|index| RPC_PORTS[index])
    };
    match (
        Conf::distinct_ports(&conf.rpc_ports).as_slice(),
        Conf::distinct_ports(&conf.grpc_ports).as_slice(),
    ) {
        // The one JSON-RPC listener it names beside at most one gRPC port.
        ([rpc], [] | [_]) => Some(*rpc),
        // No JSON-RPC listener named: bchd's default ports.
        ([], [] | [_]) => default_rpc(),
        // Several distinct ports for either transport: no single node.
        _ => None,
    }
}

/// The SHA-256 of the rpc.cert of a bchd JSON-RPC listener at `host:port` on
/// this computer.
pub(crate) fn rpc_certificate_pin(host: &str, port: u16) -> Option<[u8; 32]> {
    certificate_pin_in(host, port, false, &home_dirs())
}

/// The SHA-256 of the rpc.cert of a bchd gRPC listener at `host:port` on this
/// computer.
pub(crate) fn grpc_certificate_pin(host: &str, port: u16) -> Option<[u8; 32]> {
    certificate_pin_in(host, port, true, &home_dirs())
}

fn certificate_pin_in(host: &str, port: u16, is_grpc: bool, dirs: &[PathBuf]) -> Option<[u8; 32]> {
    let (dir, conf) = local_matching(host, dirs, |conf| {
        if is_grpc {
            conf.serves_grpc(port)
        } else {
            conf.serves_rpc(port)
        }
    })?;
    cert_pin(&dir, &conf)
}

/// The first certificate in a PEM file, as DER.
pub(crate) fn pem_certificate(pem: &str) -> Option<Vec<u8>> {
    use base64::Engine;
    let start = pem.find("-----BEGIN CERTIFICATE-----")? + "-----BEGIN CERTIFICATE-----".len();
    let end = start + pem[start..].find("-----END CERTIFICATE-----")?;
    let body: String = pem[start..end]
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .collect();
    base64::engine::general_purpose::STANDARD.decode(body).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONF: &str = "[Application Options]\n\
        ; a comment\n\
        rpcuser=alice\n\
        rpcpass = secret ; trailing\n\
        grpclisten=0.0.0.0:48335\n\
        rpclisten=127.0.0.1:48334\n\
        grpcauthtoken=tok\n";

    fn home_with(conf: Option<&str>, cert: Option<&str>) -> PathBuf {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "pickaxe-bchd-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        if let Some(conf) = conf {
            std::fs::write(dir.join("bchd.conf"), conf).unwrap();
        }
        if let Some(cert) = cert {
            std::fs::write(dir.join("rpc.cert"), cert).unwrap();
        }
        dir
    }

    // A self-signed certificate's PEM; only its bytes matter here.
    const PEM: &str = "-----BEGIN CERTIFICATE-----\nAAECAwQF\nBgc=\n-----END CERTIFICATE-----\n";

    #[test]
    fn bchd_conf_gives_its_login_token_and_ports() {
        let conf = Conf::parse(CONF);
        assert_eq!(conf.rpcuser.as_deref(), Some("alice"));
        assert_eq!(conf.rpcpass.as_deref(), Some("secret"));
        assert_eq!(conf.grpcauthtoken.as_deref(), Some("tok"));
        assert!(conf.rpc_ports.contains(&48334) && conf.grpc_ports.contains(&48335));
        // bchd listens where its configuration says, so its own ports answer
        // and a default one does not: something else may sit on 8334.
        assert!(conf.serves(48334) && conf.serves(48335));
        assert!(!conf.serves(8334) && !conf.serves(8335) && !conf.serves(8332));

        // A transport the configuration does not name keeps its defaults.
        let grpc_only = Conf::parse("[Application Options]\ngrpclisten=0.0.0.0:9335\n");
        assert!(grpc_only.serves(9335) && grpc_only.serves(8334));
        assert!(!grpc_only.serves(8335));
    }

    // What: a named listener ends its transport's defaults, so a default
    // port no longer identifies this bchd.
    // Why: bchd can answer gRPC on 8335 and JSON-RPC on 9334. Treating 8334
    // as bchd's would send bchd's login to whatever listens there.
    // Look here if: bchd's login or token goes to an unexpected port.
    #[test]
    fn a_named_listener_is_the_only_port_of_its_transport() {
        let conf = Conf::parse(
            "[Application Options]\n\
             rpclisten=127.0.0.1:9334\n\
             grpclisten=0.0.0.0:8335\n\
             rpcuser=alice\n\
             rpcpass=secret\n",
        );
        assert!(conf.serves(9334) && conf.serves(8335));
        assert!(!conf.serves(8334) && !conf.serves(48334));
    }

    // What: bchd's login and certificate are used only for this computer
    // and only at a port bchd serves.
    // Why: a password from bchd.conf must not reach another computer or
    // another program on this one.
    // Look here if: a local bchd wants its login, or one leaks.
    #[test]
    fn local_bchd_files_are_used_only_for_its_own_ports_here() {
        let dir = home_with(Some(CONF), Some(PEM));
        let dirs = [dir.clone()];
        let expected_pin = crate::tls::certificate_sha256(&[0, 1, 2, 3, 4, 5, 6, 7]);
        assert_eq!(
            login_in("127.0.0.1", 48334, &dirs),
            Some(("alice:secret".to_owned(), expected_pin))
        );
        // Transport-specific: JSON-RPC login never goes to a gRPC listener, and
        // gRPC token never goes to a JSON-RPC listener.
        assert_eq!(login_in("127.0.0.1", 48335, &dirs), None);
        assert_eq!(
            grpc_token_in("127.0.0.1", 48335, &dirs),
            Some(("tok".to_owned(), expected_pin))
        );
        assert_eq!(grpc_token_in("127.0.0.1", 48334, &dirs), None);
        // This bchd.conf names its own listeners, so its login is not sent
        // to the default RPC port (another program may hold it).
        assert_eq!(login_in("localhost", 8334, &dirs), None);
        assert_eq!(login_in("192.168.1.20", 48334, &dirs), None);
        assert_eq!(login_in("127.0.0.1", 8332, &dirs), None);
        let pin = certificate_pin_in("[::1]", 48335, true, &dirs).unwrap();
        assert_eq!(pin, expected_pin);
        assert_eq!(certificate_pin_in("[::1]", 48335, false, &dirs), None);
        assert_eq!(certificate_pin_in("10.0.0.5", 48335, true, &dirs), None);
        // An unparseable rpc.cert cannot pin the peer, so no credentials load.
        let bad_cert = home_with(Some(CONF), Some("not a pem certificate"));
        assert_eq!(
            login_in("127.0.0.1", 48334, std::slice::from_ref(&bad_cert)),
            None
        );
        assert_eq!(
            grpc_token_in("127.0.0.1", 48335, std::slice::from_ref(&bad_cert)),
            None
        );
        let _ = std::fs::remove_dir_all(bad_cert);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_bchd_folder_without_a_certificate_is_not_bchd() {
        let dir = home_with(Some(CONF), None);
        assert_eq!(
            login_in("127.0.0.1", 48334, std::slice::from_ref(&dir)),
            None
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    // What: the JSON-RPC port beside a gRPC one is the one bchd.conf names,
    // or bchd's default beside its default gRPC port, and never a guess.
    // Why: `bchd_url` puts this port in `#rpc=`, which makes mining calls go
    // there; bchd can configure rpclisten and grpclisten independently, so a
    // guessed port could be another program's.
    // Look here if: a discovered bchd has no templates, or one with a custom
    // RPC port does.
    #[test]
    fn a_bchds_json_rpc_port_comes_from_its_configuration() {
        let named = home_with(Some(CONF), Some(PEM));
        assert_eq!(
            rpc_port_in("127.0.0.1", 48335, std::slice::from_ref(&named)),
            Some(48334)
        );
        // Its gRPC port is named, so the default one is not this bchd's.
        assert_eq!(
            rpc_port_in("127.0.0.1", 8335, std::slice::from_ref(&named)),
            None
        );
        let _ = std::fs::remove_dir_all(named);

        let defaults = home_with(
            Some("[Application Options]\nrpcuser=a\nrpcpass=b\n"),
            Some(PEM),
        );
        for (grpc, rpc) in [(8335, 8334), (18335, 18334), (48335, 48334)] {
            assert_eq!(
                rpc_port_in("127.0.0.1", grpc, std::slice::from_ref(&defaults)),
                Some(rpc)
            );
        }
        // A JSON-RPC port is not what was asked for.
        assert_eq!(
            rpc_port_in("127.0.0.1", 8334, std::slice::from_ref(&defaults)),
            None
        );
        let _ = std::fs::remove_dir_all(defaults);

        // A custom gRPC listener leaves no way to know the RPC one.
        let custom = home_with(Some("grpclisten=0.0.0.0:9335\n"), Some(PEM));
        assert_eq!(
            rpc_port_in("127.0.0.1", 9335, std::slice::from_ref(&custom)),
            None
        );
        let _ = std::fs::remove_dir_all(custom);

        // The port asked about must be a gRPC listener: a JSON-RPC port that
        // happens to be 8335 is another transport's, with no port below it.
        let crossed = home_with(
            Some("rpclisten=127.0.0.1:8335\ngrpclisten=0.0.0.0:9335\n"),
            Some(PEM),
        );
        assert_eq!(
            rpc_port_in("127.0.0.1", 8335, std::slice::from_ref(&crossed)),
            None
        );
        assert_eq!(
            rpc_port_in("127.0.0.1", 9335, std::slice::from_ref(&crossed)),
            Some(8335)
        );
        let _ = std::fs::remove_dir_all(crossed);

        // One port named per address is one listener, not two.
        let addresses = home_with(
            Some(
                "rpclisten=127.0.0.1:8334\nrpclisten=[::1]:8334\n\
                 grpclisten=127.0.0.1:8335\ngrpclisten=[::1]:8335\n",
            ),
            Some(PEM),
        );
        assert_eq!(
            rpc_port_in("127.0.0.1", 8335, std::slice::from_ref(&addresses)),
            Some(8334)
        );
        // Two different JSON-RPC ports name no single node.
        let several = home_with(
            Some("rpclisten=127.0.0.1:8334\nrpclisten=127.0.0.1:9334\n"),
            Some(PEM),
        );
        assert_eq!(
            rpc_port_in("127.0.0.1", 8335, std::slice::from_ref(&several)),
            None
        );
        // Two different gRPC ports name no single node either.
        let several_grpc = home_with(
            Some(
                "rpclisten=127.0.0.1:8334\ngrpclisten=127.0.0.1:8335\ngrpclisten=127.0.0.1:9335\n",
            ),
            Some(PEM),
        );
        assert_eq!(
            rpc_port_in("127.0.0.1", 8335, std::slice::from_ref(&several_grpc)),
            None
        );
        let _ = std::fs::remove_dir_all(several_grpc);
        let _ = std::fs::remove_dir_all(several);
        let _ = std::fs::remove_dir_all(addresses);

        // Another computer has no bchd.conf here to read.
        assert_eq!(rpc_port_in("192.168.1.20", 8335, &[]), None);

        // No bchd.conf at all: bchd runs on its defaults, so they stand.
        let fresh = home_with(None, Some(PEM));
        assert_eq!(
            rpc_port_in("127.0.0.1", 8335, std::slice::from_ref(&fresh)),
            Some(8334)
        );
        let _ = std::fs::remove_dir_all(fresh);

        // A bchd.conf that exists but cannot be read leaves the port unknown,
        // even beside a certificate on disk: bchd's defaults are not evidence
        // of what it listens on. (A directory here stands in for a file the
        // process cannot read; it works the same when the test runs as root.)
        let unreadable = home_with(None, Some(PEM));
        std::fs::create_dir_all(unreadable.join("bchd.conf")).unwrap();
        for port in [8335, 8334, 18335] {
            assert_eq!(
                rpc_port_in("127.0.0.1", port, std::slice::from_ref(&unreadable)),
                None,
                "{port}"
            );
        }
        let _ = std::fs::remove_dir_all(unreadable);
    }

    #[test]
    fn pem_certificates_decode() {
        assert_eq!(pem_certificate(PEM), Some(vec![0, 1, 2, 3, 4, 5, 6, 7]));
        assert_eq!(pem_certificate("no certificate"), None);
    }
}
