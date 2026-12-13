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
fn home_dirs() -> Vec<PathBuf> {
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
    /// Ports named by `rpclisten` and `grpclisten`.
    ports: Vec<u16>,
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
                        conf.ports.push(port);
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

    /// Whether `port` is one of this bchd's.
    fn serves(&self, port: u16) -> bool {
        RPC_PORTS.contains(&port) || GRPC_PORTS.contains(&port) || self.ports.contains(&port)
    }
}

/// The local bchd whose files fit a node at `host:port`, with its folder.
fn local(host: &str, port: u16, dirs: &[PathBuf]) -> Option<(PathBuf, Conf)> {
    if !loopback(host) {
        return None;
    }
    dirs.iter().find_map(|dir| {
        let conf = Conf::read(dir).unwrap_or_default();
        let has_cert = dir.join("rpc.cert").is_file() || conf.rpccert.is_some();
        (has_cert && conf.serves(port)).then(|| (dir.clone(), conf))
    })
}

/// The JSON-RPC login bchd.conf gives a bchd at `host:port` on this computer.
pub(crate) fn login(host: &str, port: u16) -> Option<String> {
    login_in(host, port, &home_dirs())
}

fn login_in(host: &str, port: u16, dirs: &[PathBuf]) -> Option<String> {
    let (_, conf) = local(host, port, dirs)?;
    Some(format!("{}:{}", conf.rpcuser?, conf.rpcpass?))
}

/// The gRPC token bchd.conf sets for a bchd at `host:port` on this computer.
pub(crate) fn grpc_token(host: &str, port: u16) -> Option<String> {
    let (_, conf) = local(host, port, &home_dirs())?;
    conf.grpcauthtoken
}

/// The SHA-256 of the rpc.cert of a bchd at `host:port` on this computer.
pub(crate) fn certificate_pin(host: &str, port: u16) -> Option<[u8; 32]> {
    certificate_pin_in(host, port, &home_dirs())
}

fn certificate_pin_in(host: &str, port: u16, dirs: &[PathBuf]) -> Option<[u8; 32]> {
    let (dir, conf) = local(host, port, dirs)?;
    let path = conf.rpccert.unwrap_or_else(|| dir.join("rpc.cert"));
    let pem = std::fs::read_to_string(path).ok()?;
    let der = pem_certificate(&pem)?;
    Some(crate::tls::certificate_sha256(&der))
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
        assert!(conf.ports.contains(&48335) && conf.ports.contains(&48334));
        assert!(conf.serves(8334) && !conf.serves(8332));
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
        assert_eq!(
            login_in("127.0.0.1", 48334, &dirs).as_deref(),
            Some("alice:secret")
        );
        assert_eq!(
            login_in("localhost", 8334, &dirs).as_deref(),
            Some("alice:secret")
        );
        assert_eq!(login_in("192.168.1.20", 48334, &dirs), None);
        assert_eq!(login_in("127.0.0.1", 8332, &dirs), None);
        let pin = certificate_pin_in("[::1]", 48335, &dirs).unwrap();
        assert_eq!(
            pin,
            crate::tls::certificate_sha256(&[0, 1, 2, 3, 4, 5, 6, 7])
        );
        assert_eq!(certificate_pin_in("10.0.0.5", 48335, &dirs), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_bchd_folder_without_a_certificate_is_not_bchd() {
        let dir = home_with(Some(CONF), None);
        assert_eq!(
            login_in("127.0.0.1", 8334, std::slice::from_ref(&dir)),
            None
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn pem_certificates_decode() {
        assert_eq!(pem_certificate(PEM), Some(vec![0, 1, 2, 3, 4, 5, 6, 7]));
        assert_eq!(pem_certificate("no certificate"), None);
    }
}
