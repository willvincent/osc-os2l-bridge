//! DNS-SD discovery of SoundSwitch's OS2L service (`_os2l._tcp.local.`), pure Rust via `mdns-sd`.
//!
//! SoundSwitch picks a new port on every launch, so the address is looked up on every (re)connect attempt:
//! pass `move || disc.current()` to `os2l::Client::connect_with`. A background thread keeps a live map of
//! resolved instances (added, updated by re-registration, removed); `Instances::pick` is the pure selection
//! rule and is unit tested without a network.

use mdns_sd::{instance_name_unescaped, ScopedIp, ServiceDaemon, ServiceEvent};
use std::collections::{BTreeMap, HashSet};
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

pub const SERVICE_TYPE: &str = "_os2l._tcp.local.";

/// One resolved service instance.
#[derive(Debug, Clone, PartialEq)]
pub struct Instance {
    /// Readable instance name, e.g. "SoundSwitch @ Mac.localdomain".
    pub name: String,
    pub host: String,
    pub port: u16,
    pub addrs: Vec<IpAddr>,
}

/// The chosen target.
#[derive(Debug, Clone, PartialEq)]
pub struct Pick {
    pub name: String,
    pub host: String,
    /// "ip:port" (IPv6 in brackets), ready to dial.
    pub addr: String,
}

impl Pick {
    /// "SoundSwitch @ Mac (my-mac.local.) 192.0.2.5:59002" for the status line.
    pub fn describe(&self) -> String {
        format!("{} ({}) {}", self.name, self.host, self.addr)
    }
}

/// Live map of resolved instances, keyed by DNS fullname.
#[derive(Default)]
pub struct Instances {
    map: BTreeMap<String, Instance>,
    logged: HashSet<String>,
}

fn contains_ci(hay: &str, needle: &str) -> bool {
    hay.to_lowercase().contains(&needle.to_lowercase())
}

impl Instances {
    /// Adds or replaces (a restart re-registers the same name with a new port).
    pub fn upsert(&mut self, fullname: &str, inst: Instance) {
        self.map.insert(fullname.to_string(), inst);
    }

    pub fn remove(&mut self, fullname: &str) {
        self.map.remove(fullname);
    }

    /// Selection: with `filter`, only instances whose name contains it (case-insensitive); otherwise names starting
    /// with "SoundSwitch" win, and any other instance is the fallback. Address ranking: non-loopback IPv4, then
    /// non-loopback IPv6, then loopback (127.0.0.0/8, ::1) only when nothing else exists (a host resolving to both
    /// 127.0.0.1 and a LAN address must be dialed on the LAN one). Link-local IPv6 is skipped
    /// (shortcut: needs a zone id, which "ip:port" strings here cannot carry; upgrade if a setup needs it).
    /// Other candidates are logged once to stderr.
    pub fn pick(&mut self, filter: Option<&str>) -> Option<Pick> {
        let usable = |i: &&Instance| best_addr(&i.addrs).is_some();
        let mut cands: Vec<&Instance> = self
            .map
            .values()
            .filter(usable)
            .filter(|i| filter.is_none_or(|f| contains_ci(&i.name, f)))
            .collect();
        // stable sort: SoundSwitch-named first, BTreeMap order (by fullname) otherwise
        cands.sort_by_key(|i| !i.name.to_lowercase().starts_with("soundswitch"));
        let chosen = *cands.first()?;
        let pick = Pick {
            name: chosen.name.clone(),
            host: chosen.host.clone(),
            addr: format_addr(best_addr(&chosen.addrs)?, chosen.port),
        };
        let others: Vec<String> = cands.iter().skip(1).map(|i| i.name.clone()).collect();
        for o in others {
            if self.logged.insert(o.clone()) {
                eprintln!("note: also found OS2L service {o:?}; using {:?} (--service NAME picks another)", pick.name);
            }
        }
        Some(pick)
    }
}

fn best_addr(addrs: &[IpAddr]) -> Option<IpAddr> {
    let mut v: Vec<&IpAddr> = addrs
        .iter()
        .filter(|a| match a {
            IpAddr::V6(v6) => (v6.segments()[0] & 0xffc0) != 0xfe80,
            IpAddr::V4(v4) => !v4.is_link_local(), // 169.254/16: self-assigned, usually the wrong NIC
        })
        .collect();
    v.sort_by_key(|a| (a.is_loopback(), a.is_ipv6(), **a)); // non-loopback v4, non-loopback v6, then loopback; deterministic
    v.first().map(|a| **a)
}

fn format_addr(ip: IpAddr, port: u16) -> String {
    match ip {
        IpAddr::V4(a) => format!("{a}:{port}"),
        IpAddr::V6(a) => format!("[{a}]:{port}"),
    }
}

/// Browses `_os2l._tcp.local.` until dropped.
pub struct Discovery {
    state: Arc<Mutex<Instances>>,
    filter: Option<String>,
    daemon: ServiceDaemon,
    thread: Option<JoinHandle<()>>,
}

impl Discovery {
    /// `filter`: case-insensitive substring of the instance name (the `--service` option).
    pub fn start(filter: Option<String>) -> Result<Discovery, String> {
        let daemon = ServiceDaemon::new().map_err(|e| format!("mDNS: {e}"))?;
        let rx = daemon
            .browse(SERVICE_TYPE)
            .map_err(|e| format!("mDNS browse: {e}"))?;
        let state = Arc::new(Mutex::new(Instances::default()));
        let st = state.clone();
        let thread = Some(thread::spawn(move || {
            // ends when the daemon shuts down and the channel closes
            while let Ok(ev) = rx.recv() {
                match ev {
                    ServiceEvent::ServiceResolved(r) => {
                        let addrs = r.get_addresses().iter().map(ScopedIp::to_ip_addr).collect();
                        let inst = Instance {
                            name: instance_name_unescaped(r.get_fullname()),
                            host: r.get_hostname().to_string(),
                            port: r.get_port(),
                            addrs,
                        };
                        st.lock().unwrap().upsert(r.get_fullname(), inst);
                    }
                    ServiceEvent::ServiceRemoved(_, fullname) => {
                        st.lock().unwrap().remove(&fullname)
                    }
                    _ => {}
                }
            }
        }));
        Ok(Discovery {
            state,
            filter,
            daemon,
            thread,
        })
    }

    pub fn pick(&self) -> Option<Pick> {
        self.state.lock().unwrap().pick(self.filter.as_deref())
    }

    /// "ip:port" of the service to dial now, if one is known.
    pub fn current(&self) -> Option<String> {
        self.pick().map(|p| p.addr)
    }
}

impl Drop for Discovery {
    fn drop(&mut self) {
        let _ = self.daemon.shutdown();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inst(name: &str, port: u16, addrs: &[&str]) -> Instance {
        Instance {
            name: name.into(),
            host: "h.local.".into(),
            port,
            addrs: addrs.iter().map(|a| a.parse().unwrap()).collect(),
        }
    }

    #[test]
    fn empty_is_none() {
        assert_eq!(Instances::default().pick(None), None);
    }

    #[test]
    fn prefers_ipv4_and_brackets_ipv6() {
        let mut i = Instances::default();
        i.upsert(
            "a",
            inst("SoundSwitch @ Mac", 5000, &["fd00::1", "192.168.1.5"]),
        );
        assert_eq!(i.pick(None).unwrap().addr, "192.168.1.5:5000");
        i.upsert(
            "a",
            inst("SoundSwitch @ Mac", 5000, &["fe80::1", "fd00::1"]),
        );
        assert_eq!(i.pick(None).unwrap().addr, "[fd00::1]:5000");
        i.upsert("a", inst("SoundSwitch @ Mac", 5000, &["fe80::1"]));
        assert_eq!(i.pick(None), None); // link-local only: unusable
        i.upsert(
            "a",
            inst("SoundSwitch @ Mac", 5000, &["169.254.3.4", "fd00::1"]),
        );
        assert_eq!(i.pick(None).unwrap().addr, "[fd00::1]:5000"); // IPv4 link-local is skipped like fe80::
        i.upsert("a", inst("SoundSwitch @ Mac", 5000, &["169.254.3.4"]));
        assert_eq!(i.pick(None), None);
    }

    #[test]
    fn loopback_is_last_resort() {
        let addr = |a: &[&str]| {
            let mut i = Instances::default();
            i.upsert("a", inst("SoundSwitch @ Mac", 5000, a));
            i.pick(None).map(|p| p.addr)
        };
        assert_eq!(
            addr(&["127.0.0.1", "192.0.2.52"]).unwrap(),
            "192.0.2.52:5000"
        );
        assert_eq!(
            addr(&["192.0.2.52", "127.0.0.1"]).unwrap(),
            "192.0.2.52:5000"
        );
        assert_eq!(addr(&["127.0.0.1"]).unwrap(), "127.0.0.1:5000");
        assert_eq!(addr(&["::1", "192.168.1.5"]).unwrap(), "192.168.1.5:5000");
        assert_eq!(addr(&["::1", "2001:db8::5"]).unwrap(), "[2001:db8::5]:5000");
        assert_eq!(
            addr(&["127.0.0.1", "2001:db8::5"]).unwrap(),
            "[2001:db8::5]:5000"
        );
        assert_eq!(addr(&["fe80::1"]), None);
    }

    #[test]
    fn prefers_soundswitch_then_filter() {
        let mut i = Instances::default();
        i.upsert("a", inst("Aardvark Lights", 1, &["10.0.0.1"]));
        i.upsert("b", inst("SoundSwitch @ Mac", 2, &["10.0.0.2"]));
        assert_eq!(i.pick(None).unwrap().port_of(), 2);
        assert_eq!(i.pick(Some("aardvark")).unwrap().addr, "10.0.0.1:1");
        assert_eq!(i.pick(Some("nothing")), None);
        i.remove("b");
        assert_eq!(i.pick(None).unwrap().addr, "10.0.0.1:1"); // falls back to any instance
    }

    #[test]
    fn re_registration_updates_port_and_removal_clears() {
        let mut i = Instances::default();
        i.upsert("a", inst("SoundSwitch @ Mac", 59002, &["10.0.0.2"]));
        assert_eq!(i.pick(None).unwrap().addr, "10.0.0.2:59002");
        i.upsert("a", inst("SoundSwitch @ Mac", 61000, &["10.0.0.2"]));
        assert_eq!(i.pick(None).unwrap().addr, "10.0.0.2:61000");
        i.remove("a");
        assert_eq!(i.pick(None), None);
    }

    impl Pick {
        fn port_of(&self) -> u16 {
            self.addr.rsplit_once(':').unwrap().1.parse().unwrap()
        }
    }
}
