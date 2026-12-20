//! Reads the heat pump's kWh meter from a Loxone Miniserver over HTTPS.
//!
//! The Miniserver is found by its mDNS name (`miniserver.local` by default), or at a fixed
//! address from `LOXONE_HOST`. The connection goes straight to that LAN address, but TLS uses
//! the name Loxone's publicly trusted certificate is issued for,
//! `<a-b-c-d>.<serial>.dyndns.loxonecloud.com`, and checks it against the system CAs. So no DNS
//! lookup or internet is needed, and only the real Miniserver (the one holding the private key
//! for its serial) can answer. GET requests only, with a user that should have no more than
//! read access to the one Meter block.

use anyhow::{anyhow, bail, Context, Result};
use nibe_core::config::env;
use nibe_core::loxone::{certificate_host, normalize_serial, parse_meter_all, MeterReading};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};
use tracing::{info, warn};

/// How long one mDNS lookup may take.
const MDNS_TIMEOUT: Duration = Duration::from_secs(4);
/// The shortest time between two mDNS lookups, so an unreachable Miniserver does not cause a
/// lookup storm.
const MDNS_RETRY: Duration = Duration::from_secs(60);

pub struct LoxoneConfig {
    serial: String,
    user: String,
    pass: String,
    meter_uuid: String,
    /// mDNS host name with the trailing dot, e.g. `miniserver.local.`.
    mdns_name: String,
    /// Fixed address instead of mDNS.
    host: Option<Ipv4Addr>,
}

impl LoxoneConfig {
    /// `None` when `LOXONE_SERIAL` is not set: the meter is optional.
    pub fn from_env() -> Result<Option<Self>> {
        let Some(serial) = env("LOXONE_SERIAL") else {
            for key in ["LOXONE_USER", "LOXONE_PASS", "LOXONE_METER_UUID", "LOXONE_HOST"] {
                if env(key).is_some() {
                    bail!("{key} is set but LOXONE_SERIAL is not; set LOXONE_SERIAL to read the Loxone meter, or remove the LOXONE_* settings");
                }
            }
            return Ok(None);
        };
        let need = |key: &str| env(key).ok_or_else(|| anyhow!("{key} is missing (needed because LOXONE_SERIAL is set)"));
        let meter_uuid = need("LOXONE_METER_UUID")?.trim().to_string();
        if meter_uuid.is_empty() || !meter_uuid.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
            bail!("LOXONE_METER_UUID={meter_uuid:?} is not a Loxone uuid (e.g. 21cbdbf6-0003-ce89-ffff8d4e3d0e32ae)");
        }
        let host = env("LOXONE_HOST")
            .map(|h| h.trim().parse::<Ipv4Addr>().map_err(|_| anyhow!("LOXONE_HOST={h:?} is not an IPv4 address")))
            .transpose()?;
        Ok(Some(Self {
            serial: normalize_serial(&serial).context("LOXONE_SERIAL")?,
            user: need("LOXONE_USER")?,
            pass: need("LOXONE_PASS")?,
            meter_uuid,
            mdns_name: mdns_hostname(&env("LOXONE_MDNS_NAME").unwrap_or_else(|| "miniserver.local".into()))?,
            host,
        }))
    }

    pub fn describe(&self) -> String {
        match self.host {
            Some(ip) => format!("Loxone meter {} on {} (LOXONE_HOST), serial {}", self.meter_uuid, ip, self.serial),
            None => format!("Loxone meter {} via mDNS {}, serial {}", self.meter_uuid, self.mdns_name, self.serial),
        }
    }
}

/// The mDNS host name in the form the resolver wants: ending in `.local.`.
fn mdns_hostname(name: &str) -> Result<String> {
    let n = name.trim().trim_end_matches('.').to_ascii_lowercase();
    if !n.ends_with(".local") || n == ".local" || n.contains(char::is_whitespace) {
        bail!("LOXONE_MDNS_NAME={name:?} must be an mDNS host name such as miniserver.local");
    }
    Ok(format!("{n}."))
}

/// The meter reader. Keeps the Miniserver's address and an HTTP client for it, and looks the
/// address up again when the Miniserver cannot be reached (for example after a DHCP change).
pub struct Loxone {
    cfg: LoxoneConfig,
    conn: Option<(Ipv4Addr, reqwest::Client)>,
    last_lookup: Option<Instant>,
    fails: u32,
}

impl Loxone {
    pub fn new(cfg: LoxoneConfig) -> Self {
        Self { cfg, conn: None, last_lookup: None, fails: 0 }
    }

    /// Reads the meter once. Logs the first failure and then every 60th, and when it works again.
    pub async fn read(&mut self) -> Result<MeterReading> {
        let res = self.try_read().await;
        match &res {
            Ok(_) => {
                if self.fails > 0 {
                    info!("Loxone meter readable again after {} failed reads", self.fails);
                }
                self.fails = 0;
            }
            Err(e) => {
                self.fails += 1;
                if self.fails == 1 || self.fails % 60 == 0 {
                    warn!("reading the Loxone meter failed ({}x): {e:#}", self.fails);
                }
            }
        }
        res
    }

    async fn try_read(&mut self) -> Result<MeterReading> {
        let (ip, client) = self.connection().await?;
        let host = certificate_host(ip, &self.cfg.serial);
        let url = format!("https://{host}/jdev/sps/io/{}/all", self.cfg.meter_uuid);
        let resp = match client.get(&url).basic_auth(&self.cfg.user, Some(&self.cfg.pass)).send().await {
            Ok(r) => r,
            Err(e) => {
                // Unreachable: forget the address, so the next read looks it up again.
                if e.is_connect() || e.is_timeout() {
                    self.conn = None;
                }
                let hint = if format!("{e:#}").to_lowercase().contains("certificate") {
                    format!(" (the Miniserver's certificate is not valid for {host}: check LOXONE_SERIAL)")
                } else {
                    String::new()
                };
                return Err(anyhow!(e).context(format!("GET {url} at {ip}{hint}")));
            }
        };
        let status = resp.status();
        let body = resp.bytes().await.with_context(|| format!("reading the response of {url}"))?;
        if status == reqwest::StatusCode::UNAUTHORIZED {
            bail!("GET {url}: HTTP 401 (wrong LOXONE_USER/LOXONE_PASS, or the user lacks the Web/Apps right)");
        }
        if !status.is_success() {
            bail!("GET {url}: HTTP {status}");
        }
        parse_meter_all(&body).with_context(|| format!("GET {url}"))
    }

    /// The current address and client, after an mDNS lookup if needed.
    async fn connection(&mut self) -> Result<(Ipv4Addr, reqwest::Client)> {
        if let Some(c) = &self.conn {
            return Ok(c.clone());
        }
        let ip = match self.cfg.host {
            Some(ip) => ip,
            None => {
                if self.last_lookup.is_some_and(|t| t.elapsed() < MDNS_RETRY) {
                    bail!("Miniserver not found via mDNS {}; retrying within a minute", self.cfg.mdns_name);
                }
                self.last_lookup = Some(Instant::now());
                let name = self.cfg.mdns_name.clone();
                let ip = tokio::task::spawn_blocking(move || mdns_lookup(&name, MDNS_TIMEOUT)).await??;
                info!("Miniserver {} found via mDNS at {ip}", self.cfg.mdns_name);
                ip
            }
        };
        let client = build_client(ip, &certificate_host(ip, &self.cfg.serial))?;
        self.conn = Some((ip, client.clone()));
        Ok((ip, client))
    }
}

/// A client that sends requests for `host` straight to `ip:443` and checks the certificate
/// for `host` against the system CAs. Redirects are not followed, so the credentials never go
/// anywhere else.
fn build_client(ip: Ipv4Addr, host: &str) -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .resolve(host, SocketAddr::new(IpAddr::V4(ip), 443))
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .connect_timeout(Duration::from_secs(5))
        .pool_idle_timeout(Duration::from_secs(30))
        .user_agent("nibe-collector/0.1")
        .build()
        .context("building the Loxone HTTP client")
}

/// Resolves an mDNS host name to its first IPv4 address. Blocking; run it on a blocking thread.
fn mdns_lookup(name: &str, timeout: Duration) -> Result<Ipv4Addr> {
    use mdns_sd::{HostnameResolutionEvent, ServiceDaemon};
    let daemon = ServiceDaemon::new().context("starting mDNS")?;
    let rx = daemon.resolve_hostname(name, Some(timeout.as_millis() as u64)).context("mDNS lookup")?;
    let deadline = Instant::now() + timeout + Duration::from_millis(500);
    let mut found = None;
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        match rx.recv_timeout(left) {
            Ok(HostnameResolutionEvent::AddressesFound(_, addrs)) => {
                if let Some(ip) = first_ipv4(addrs.iter().map(|a| a.to_ip_addr())) {
                    found = Some(ip);
                    break;
                }
            }
            Ok(HostnameResolutionEvent::SearchTimeout(_) | HostnameResolutionEvent::SearchStopped(_)) | Err(_) => break,
            Ok(_) => {}
        }
    }
    let _ = daemon.stop_resolve_hostname(name);
    let _ = daemon.shutdown();
    found.ok_or_else(|| anyhow!("no IPv4 address for {name} via mDNS within {} s; set LOXONE_HOST if multicast does not reach this host", timeout.as_secs()))
}

/// The lowest IPv4 address, so a host with several addresses always gives the same one.
fn first_ipv4(addrs: impl Iterator<Item = IpAddr>) -> Option<Ipv4Addr> {
    addrs
        .filter_map(|a| match a {
            IpAddr::V4(v4) if !v4.is_loopback() && !v4.is_link_local() => Some(v4),
            _ => None,
        })
        .min()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mdns_names() {
        assert_eq!(mdns_hostname("miniserver.local").unwrap(), "miniserver.local.");
        assert_eq!(mdns_hostname("Miniserver.local.").unwrap(), "miniserver.local.");
        assert!(mdns_hostname("miniserver").is_err());
        assert!(mdns_hostname(".local").is_err());
        assert!(mdns_hostname("192.168.20.12").is_err());
    }

    #[test]
    fn ipv4_is_preferred_and_stable() {
        let addrs = ["fe80::1", "192.168.20.12", "169.254.3.4", "10.0.0.5"].map(|s| s.parse::<IpAddr>().unwrap());
        assert_eq!(first_ipv4(addrs.into_iter()), Some(Ipv4Addr::new(10, 0, 0, 5)));
        assert_eq!(first_ipv4(["fe80::1".parse().unwrap()].into_iter()), None);
    }
}
