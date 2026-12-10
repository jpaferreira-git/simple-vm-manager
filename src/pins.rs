//! The servers' certificates, pinned as first seen (as ssh does with a server's key).
//!
//! XenServer, XCP-ng, ESXi and Proxmox make certificates of their own, which no authority signs,
//! so they can't be checked as a browser checks a web site's. Instead, the first certificate an
//! address shows is kept (its SHA-256, in certificates.txt in the settings folder), and from then
//! on that address must show the same one: a different certificate stops the connection before
//! anything is sent, password included, as someone between this computer and the server could be
//! posing as it. When a server's certificate really changed (renewed, or the server reinstalled),
//! the app asks (`Dialog::CertChanged`) whether to trust the new one; when the app renews one
//! itself, it takes the new one by itself (`expect_new`).

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// A certificate's SHA-256, as 64 lowercase hex digits.
pub fn fingerprint(der: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(der).iter().map(|b| format!("{:02x}", b)).collect()
}

/// A fingerprint as people compare them: pairs of capitals between colons, in two lines.
pub fn shown(fp: &str) -> String {
    let pairs: Vec<String> = fp.as_bytes().chunks(2).map(|p| String::from_utf8_lossy(p).to_uppercase()).collect();
    let half = pairs.len().div_ceil(2);
    format!("{}\n{}", pairs[..half].join(":"), pairs[half..].join(":"))
}

#[derive(Default)]
struct Store {
    /// address (as the app connects to it, lowercase) → fingerprint
    pins: HashMap<String, String>,
    /// Addresses that showed another certificate than the one pinned: (pinned, shown), till the
    /// owner says what to do.
    changed: HashMap<String, (String, String)>,
    /// Addresses whose certificate this app is renewing: the next new one is taken, till then.
    expected: HashMap<String, Instant>,
    /// (address, certificate) the owner didn't trust: not asked about again while the app runs.
    refused: HashSet<(String, String)>,
    loaded: bool,
}

fn store() -> &'static Mutex<Store> {
    static S: OnceLock<Mutex<Store>> = OnceLock::new();
    S.get_or_init(Default::default)
}

fn file() -> Option<std::path::PathBuf> {
    if cfg!(test) {
        return None; // (tests keep theirs in memory)
    }
    crate::app::config_dir().map(|d| d.join("certificates.txt"))
}

fn key(host: &str) -> String {
    host.trim().trim_start_matches('[').trim_end_matches(']').to_lowercase()
}

fn loaded(s: &mut Store) {
    if s.loaded {
        return;
    }
    s.loaded = true;
    let Some(text) = file().and_then(|f| std::fs::read_to_string(f).ok()) else { return };
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
        if let Some((h, fp)) = line.split_once(char::is_whitespace) {
            let fp = fp.trim().to_lowercase();
            if fp.len() == 64 && fp.bytes().all(|b| b.is_ascii_hexdigit()) {
                s.pins.insert(key(h), fp);
            }
        }
    }
}

fn save(s: &Store) {
    let Some(f) = file() else { return };
    let mut rows: Vec<_> = s.pins.iter().collect();
    rows.sort();
    let mut text = String::from("# Simple VM Manager: each server's certificate (SHA-256) as first seen; a different one stops the connection.\n");
    for (h, fp) in rows {
        text.push_str(&format!("{} {}\n", h, fp));
    }
    if let Some(dir) = f.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = f.with_extension("txt.new");
    if std::fs::write(&tmp, text).is_ok() {
        let _ = std::fs::rename(&tmp, &f);
    }
}

/// The fingerprint pinned for `host`, if any.
pub fn pinned(host: &str) -> Option<String> {
    let mut s = store().lock().unwrap();
    loaded(&mut s);
    s.pins.get(&key(host)).cloned()
}

/// Trusts `fp` for `host` from now on (the owner said so, on Dialog::CertChanged).
pub fn trust(host: &str, fp: &str) {
    let mut s = store().lock().unwrap();
    loaded(&mut s);
    s.pins.insert(key(host), fp.to_lowercase());
    s.changed.remove(&key(host));
    save(&s);
}

/// The owner didn't trust it: still refused, and not asked about again while the app runs.
pub fn dismiss(host: &str) {
    let mut s = store().lock().unwrap();
    if let Some((_, shown)) = s.changed.remove(&key(host)) {
        s.refused.insert((key(host), shown));
    }
}

/// This app is renewing `host`'s certificate: the next new one it shows in the next minutes is
/// taken and pinned (the old one, still shown till the server restarts its HTTPS, stays good).
pub fn expect_new(host: &str) {
    store().lock().unwrap().expected.insert(key(host), Instant::now());
}

/// An address that showed another certificate, not yet answered: (address, pinned, shown).
pub fn changed() -> Option<(String, String, String)> {
    let s = store().lock().unwrap();
    s.changed.iter().min_by(|a, b| a.0.cmp(b.0)).map(|(h, (old, new))| (h.clone(), old.clone(), new.clone()))
}

/// A certificate that isn't the one pinned for its address.
#[derive(Debug, Clone, PartialEq)]
pub struct Changed {
    pub host: String,
    pub pinned: String,
    pub shown: String,
}

impl std::fmt::Display for Changed {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{}'s certificate isn't the one it had when this app last connected to it, so nothing was sent. If it was renewed (or the server reinstalled), trust the new one when the app asks; if not, someone between this computer and the server may be posing as it.", self.host)
    }
}

impl std::error::Error for Changed {}

/// Checks the certificate `host` showed: the first one is pinned; another one than the pinned is
/// refused (and kept for the owner to decide on), unless this app is renewing it.
pub fn check(host: &str, der: &[u8]) -> Result<(), Changed> {
    let fp = fingerprint(der);
    let k = key(host);
    let mut s = store().lock().unwrap();
    loaded(&mut s);
    let pinned = s.pins.get(&k).cloned();
    match pinned {
        None => {
            s.pins.insert(k, fp);
            save(&s);
            Ok(())
        }
        Some(p) if p == fp => Ok(()),
        Some(p) => {
            if s.expected.get(&k).map_or(false, |t| t.elapsed() < Duration::from_secs(600)) {
                s.expected.remove(&k);
                s.pins.insert(k, fp);
                save(&s);
                return Ok(());
            }
            if !s.refused.contains(&(k.clone(), fp.clone())) {
                s.changed.insert(k, (p.clone(), fp.clone()));
            }
            Err(Changed { host: host.to_string(), pinned: p, shown: fp })
        }
    }
}

/// The certificate change behind a connection's error, if that's what it was.
pub fn in_error(e: &(dyn std::error::Error + 'static)) -> Option<Changed> {
    let mut at: Option<&(dyn std::error::Error + 'static)> = Some(e);
    while let Some(x) = at {
        if let Some(c) = x.downcast_ref::<Changed>() {
            return Some(c.clone());
        }
        if let Some(io) = x.downcast_ref::<std::io::Error>() {
            if let Some(c) = io.get_ref().and_then(|i| i.downcast_ref::<Changed>()) {
                return Some(c.clone());
            }
        }
        at = x.source();
    }
    None
}

#[cfg(test)]
pub fn forget(host: &str) {
    let mut s = store().lock().unwrap();
    s.pins.remove(&key(host));
    s.changed.remove(&key(host));
}

/// TLS that takes a server's own certificate (no authority signs it) and checks it against the
/// one pinned for its address.
pub struct PinnedTls {
    tls: native_tls::TlsConnector,
}

impl PinnedTls {
    pub fn new() -> Arc<PinnedTls> {
        let tls = native_tls::TlsConnector::builder().danger_accept_invalid_certs(true).danger_accept_invalid_hostnames(true).build().expect("TLS is available");
        Arc::new(PinnedTls { tls })
    }

    /// A TLS connection to `host` over `s`, its certificate checked.
    pub fn open<S: Read + Write + std::fmt::Debug + 'static>(&self, host: &str, s: S) -> std::io::Result<native_tls::TlsStream<S>> {
        let t = self.tls.connect(host, s).map_err(|e| match e {
            native_tls::HandshakeError::Failure(e) => std::io::Error::new(std::io::ErrorKind::ConnectionAborted, e),
            native_tls::HandshakeError::WouldBlock(_) => std::io::Error::new(std::io::ErrorKind::TimedOut, "the secure connection's start timed out"),
        })?;
        let der = t.peer_certificate().ok().flatten().and_then(|c| c.to_der().ok()).ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "the server showed no certificate"))?;
        check(host, &der).map_err(|c| std::io::Error::new(std::io::ErrorKind::PermissionDenied, c))?;
        Ok(t)
    }
}

impl ureq::TlsConnector for PinnedTls {
    fn connect(&self, dns_name: &str, io: Box<dyn ureq::ReadWrite>) -> Result<Box<dyn ureq::ReadWrite>, ureq::Error> {
        Ok(Box::new(self.open(dns_name, io)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_certificate_is_kept_and_another_refused() {
        let host = "192.0.2.10";
        assert_eq!(check(host, b"first"), Ok(()));
        assert_eq!(pinned(host), Some(fingerprint(b"first")));
        assert_eq!(check("192.0.2.10", b"first"), Ok(()), "the same one again");
        let e = check(host, b"someone else's").unwrap_err();
        assert_eq!((e.pinned.as_str(), e.shown.as_str()), (fingerprint(b"first").as_str(), fingerprint(b"someone else's").as_str()));
        assert!(e.to_string().contains("posing as it"));
        assert_eq!(changed().filter(|c| c.0 == host).map(|c| c.2), Some(fingerprint(b"someone else's")));
        // found inside an I/O error, as ureq hands it back
        let io = std::io::Error::new(std::io::ErrorKind::PermissionDenied, e.clone());
        assert_eq!(in_error(&io), Some(e.clone()));
        // trusted: the new one is pinned, and nothing waits any more
        trust(host, &e.shown);
        assert_eq!(check(host, b"someone else's"), Ok(()));
        assert!(changed().map_or(true, |c| c.0 != host));
        assert!(check(host, b"first").is_err(), "the old one isn't good any more");
        // not trusted: refused still, and not asked about again
        dismiss(host);
        assert!(check(host, b"first").is_err());
        assert!(changed().map_or(true, |c| c.0 != host));
    }

    #[test]
    fn a_certificate_the_app_renews_is_taken() {
        let host = "192.0.2.20";
        check(host, b"old").unwrap();
        expect_new(host);
        assert_eq!(check(host, b"old"), Ok(()), "the old one still, till the server restarts its HTTPS");
        assert_eq!(check(host, b"renewed"), Ok(()));
        assert_eq!(pinned(host), Some(fingerprint(b"renewed")));
        assert!(check(host, b"another").is_err(), "taken once only");
        dismiss(host);
    }

    #[test]
    fn fingerprints_as_people_compare_them() {
        assert_eq!(fingerprint(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(shown(&fingerprint(b"abc")), "BA:78:16:BF:8F:01:CF:EA:41:41:40:DE:5D:AE:22:23\nB0:03:61:A3:96:17:7A:9C:B4:10:FF:61:F2:00:15:AD");
    }
}
