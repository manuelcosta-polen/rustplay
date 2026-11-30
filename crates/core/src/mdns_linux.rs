// mDNS/DNS-SD on Linux, built on the pure-Rust `mdns-sd` responder. It coexists with
// avahi-daemon (both bind 5353 with SO_REUSEPORT), so no system service is required.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::OnceLock;
use std::time::Duration;

use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};

use crate::{Error, Result};

const TEARDOWN_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone)]
pub struct ServiceSpec {
    pub instance: String,
    pub service_type: &'static str,
    pub port: u16,
    pub txt: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredDevice {
    pub instance: String,
    pub service_type: String,
    pub host: String,
    pub addrs: Vec<IpAddr>,
    pub port: u16,
    pub txt: HashMap<String, String>,
}

impl DiscoveredDevice {
    pub fn display_name(&self) -> &str {
        self.instance
            .split_once('@')
            .map_or(&self.instance, |(_, name)| name)
    }

    pub fn device_id(&self) -> Option<&str> {
        self.txt.get("deviceid").map(String::as_str)
    }
}

pub fn parse_txt_entry(entry: &str) -> (String, String) {
    match entry.split_once('=') {
        Some((k, v)) => (k.to_string(), v.to_string()),
        None => (entry.to_string(), String::new()),
    }
}

// "AA@Name._raop._tcp.local" -> "AA@Name"
pub fn split_instance(full: &str, service_type: &str) -> Option<String> {
    let trimmed = full.strip_suffix('.').unwrap_or(full);
    let suffix = format!(".{service_type}.local");
    let cut = trimmed.len().checked_sub(suffix.len())?;
    if !trimmed.is_char_boundary(cut) || !trimmed[cut..].eq_ignore_ascii_case(&suffix) {
        return None;
    }
    let instance = &trimmed[..cut];
    (!instance.is_empty()).then(|| instance.to_string())
}

fn mdns_error(e: mdns_sd::Error) -> Error {
    Error::protocol(format!("mDNS: {e}"))
}

// One responder per process, shared by every registration and browser.
fn daemon() -> Result<&'static ServiceDaemon> {
    static DAEMON: OnceLock<std::result::Result<ServiceDaemon, String>> = OnceLock::new();
    DAEMON
        .get_or_init(|| ServiceDaemon::new().map_err(|e| e.to_string()))
        .as_ref()
        .map_err(|e| Error::protocol(format!("mDNS: no se pudo iniciar el respondedor: {e}")))
}

pub fn local_host_name() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "linux".into())
}

// Avahi already owns "<hostname>.local"; publishing our own A/AAAA records under a separate
// name avoids fighting it over the same records.
fn service_host() -> String {
    let base: String = local_host_name()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    format!("{base}-rustplay.local.")
}

fn type_domain(service_type: &str) -> String {
    format!("{service_type}.local.")
}

pub struct Registration {
    fullname: String,
}

impl Drop for Registration {
    fn drop(&mut self) {
        let Ok(daemon) = daemon() else { return };
        match daemon.unregister(&self.fullname) {
            Ok(rx) => {
                if rx.recv_timeout(TEARDOWN_TIMEOUT).is_err() {
                    tracing::warn!("mDNS: la baja del servicio no terminó a tiempo");
                }
            }
            Err(e) => tracing::warn!("mDNS: no se pudo dar de baja el servicio: {e}"),
        }
    }
}

pub async fn register(spec: ServiceSpec) -> Result<Registration> {
    let daemon = daemon()?;
    let info = ServiceInfo::new(
        &type_domain(spec.service_type),
        &spec.instance,
        &service_host(),
        "",
        spec.port,
        spec.txt.as_slice(),
    )
    .map_err(mdns_error)?
    .enable_addr_auto();
    let fullname = info.get_fullname().to_string();
    daemon.register(info).map_err(mdns_error)?;
    Ok(Registration { fullname })
}

pub struct Browser {
    events: mdns_sd::Receiver<ServiceEvent>,
    ty_domain: String,
    service_type: &'static str,
    seen: HashMap<String, DiscoveredDevice>,
}

impl Browser {
    pub async fn next(&mut self) -> Option<DiscoveredDevice> {
        loop {
            let ServiceEvent::ServiceResolved(resolved) = self.events.recv_async().await.ok()?
            else {
                continue;
            };
            let unescaped = mdns_sd::instance_name_unescaped(&resolved.fullname);
            let Some(instance) = split_instance(&unescaped, self.service_type) else {
                continue;
            };
            let mut addrs: Vec<IpAddr> =
                resolved.addresses.iter().map(|a| a.to_ip_addr()).collect();
            addrs.sort();
            addrs.dedup();
            let txt = resolved
                .get_properties()
                .iter()
                .map(|p| (p.key().to_string(), p.val_str().to_string()))
                .collect();
            let dev = DiscoveredDevice {
                instance: instance.clone(),
                service_type: self.service_type.to_string(),
                host: resolved.host.trim_end_matches('.').to_string(),
                addrs,
                port: resolved.port,
                txt,
            };
            if self.seen.get(&instance) == Some(&dev) {
                continue;
            }
            self.seen.insert(instance, dev.clone());
            return Some(dev);
        }
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        if let Ok(daemon) = daemon() {
            let _ = daemon.stop_browse(&self.ty_domain);
        }
    }
}

pub fn browse(service_type: &'static str) -> Result<Browser> {
    let ty_domain = type_domain(service_type);
    let events = daemon()?.browse(&ty_domain).map_err(mdns_error)?;
    Ok(Browser {
        events,
        ty_domain,
        service_type,
        seen: HashMap::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn txt_entries() {
        assert_eq!(parse_txt_entry("a=b"), ("a".into(), "b".into()));
        assert_eq!(parse_txt_entry("flag"), ("flag".into(), String::new()));
    }

    #[test]
    fn instance_split() {
        assert_eq!(
            split_instance("AABBCCDDEEFF@Sala._raop._tcp.local", "_raop._tcp").as_deref(),
            Some("AABBCCDDEEFF@Sala")
        );
        assert_eq!(split_instance("x._raop._tcp.local", "_airplay._tcp"), None);
    }
}
