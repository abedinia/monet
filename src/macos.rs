//! Parsers for the macOS system tools Monet reads: nettop (per-connection
//! bytes, RTT and owners), netstat -ibdn (interface counters), ifconfig -a
//! and netstat -rn. The parsers are platform-neutral so they are tested
//! everywhere; only the commands that feed them run on macOS.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use crate::{collector::{Connection, Counters}, inet_diag::TcpSample};
use std::{
    collections::{hash_map::DefaultHasher, BTreeMap, HashMap},
    hash::{Hash, Hasher},
    net::{IpAddr, SocketAddr},
};

/// One socket row from nettop, with its owning process.
#[derive(Clone, Debug, PartialEq)]
pub struct NettopSocket {
    pub protocol: String,
    pub local: String,
    pub remote: String,
    pub interface: String,
    pub state: String,
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub retransmitted: u64,
    pub rtt_us: u32,
    pub process: String,
    pub pid: u32,
}

impl NettopSocket {
    pub fn is_tcp(&self) -> bool { self.protocol.starts_with("TCP") }
    pub fn is_quic(&self) -> bool { self.protocol.starts_with("QUIC") }

    /// A stable id from the protocol, endpoints and owner, so the flow tracker
    /// sees the same connection on every sample.
    pub fn id(&self) -> u64 {
        let mut hasher = DefaultHasher::new();
        (&self.protocol, &self.local, &self.remote, self.pid).hash(&mut hasher);
        hasher.finish() | 1
    }

    pub fn connection(&self) -> Connection {
        Connection {
            protocol: self.protocol.clone(), local: self.local.clone(), remote: self.remote.clone(),
            state: self.state.clone(), uid: 0, inode: self.id(), tx_queue: 0, rx_queue: 0,
            process: Some(self.process.clone()).filter(|name| !name.is_empty()),
            pid: Some(self.pid).filter(|pid| *pid != 0),
        }
    }

    /// TCP and QUIC conversations with concrete endpoints become flows.
    pub fn sample(&self) -> Option<TcpSample> {
        if !(self.is_tcp() || self.is_quic()) || self.state == "LISTEN" { return None; }
        let local: SocketAddr = self.local.parse().ok()?;
        let remote: SocketAddr = self.remote.parse().ok()?;
        if remote.port() == 0 || remote.ip().is_unspecified() { return None; }
        Some(TcpSample {
            cookie: self.id(), inode: self.id(), local, remote,
            state: state_code(&self.state), download: self.bytes_in, upload_acked: self.bytes_out,
            rtt_us: self.rtt_us, retransmits: self.retransmitted.min(u32::MAX as u64) as u32,
        })
    }
}

/// The Linux TCP state numbers the flow tracker and its labels use.
pub fn state_code(state: &str) -> u8 {
    match state {
        "ESTABLISHED" => 1, "SYN_SENT" => 2, "SYN_RECV" => 3, "FIN_WAIT1" => 4, "FIN_WAIT2" => 5,
        "TIME_WAIT" => 6, "CLOSED" => 7, "CLOSE_WAIT" => 8, "LAST_ACK" => 9, "LISTEN" => 10, "CLOSING" => 11,
        _ => 0,
    }
}

fn tcp_state(raw: &str) -> String {
    match raw {
        "Established" => "ESTABLISHED", "Listen" => "LISTEN", "SynSent" => "SYN_SENT",
        "SynReceived" => "SYN_RECV", "FinWait1" => "FIN_WAIT1", "FinWait2" => "FIN_WAIT2",
        "CloseWait" => "CLOSE_WAIT", "Closing" => "CLOSING", "LastAck" => "LAST_ACK",
        "TimeWait" => "TIME_WAIT", "Closed" => "CLOSED", "" => "UNKNOWN",
        other => return other.to_uppercase(),
    }.into()
}

/// "393.34 ms", "12 us" or "1.2 s" in microseconds.
fn rtt(raw: &str) -> u32 {
    let raw = raw.trim();
    let (value, unit) = raw.split_once(' ').unwrap_or((raw, "ms"));
    let Ok(value) = value.parse::<f64>() else { return 0 };
    let scale = match unit { "us" | "µs" => 1.0, "s" => 1_000_000.0, _ => 1000.0 };
    (value * scale).round().clamp(0.0, u32::MAX as f64) as u32
}

/// nettop endpoints: IPv4 is "ip:port", IPv6 is "ip.port", "*" is a wildcard
/// and IPv6 hosts may carry a "%scope". Returns Linux-style "ip:port" or
/// "[ip]:port" text that parses back into a SocketAddr.
pub fn endpoint(raw: &str, ipv6: bool) -> Option<String> {
    let (host, port) = if ipv6 { raw.rsplit_once('.')? } else { raw.rsplit_once(':')? };
    let host = host.split('%').next().unwrap_or(host);
    let port: u16 = if port == "*" { 0 } else { port.parse().ok()? };
    let ip: IpAddr = match (host, ipv6) {
        ("*", false) => IpAddr::from([0, 0, 0, 0]),
        ("*", true) => IpAddr::from([0u16; 8]),
        (host, _) => host.parse().ok()?,
    };
    Some(SocketAddr::new(ip, port).to_string())
}

/// Parses "nettop -L 1 -x -n -J ..." CSV. Columns are read by header name, so
/// any column order works.
pub fn parse_nettop(raw: &str) -> Vec<NettopSocket> {
    let mut lines = raw.lines();
    let Some(header) = lines.find(|line| line.starts_with(',')) else { return Vec::new() };
    let columns: Vec<&str> = header.trim_end_matches(',').split(',').skip(1).collect();
    let index = |name: &str| columns.iter().position(|column| *column == name);
    let (iface, state, bytes_in, bytes_out, retx, rtt_avg) =
        (index("interface"), index("state"), index("bytes_in"), index("bytes_out"), index("re-tx"), index("rtt_avg"));
    let mut process = (String::new(), 0u32);
    let mut sockets = Vec::new();
    for line in lines {
        let line = line.strip_suffix(',').unwrap_or(line);
        // Values never contain commas, so split them off the right; the
        // remaining name may contain anything.
        let mut parts: Vec<&str> = line.rsplitn(columns.len() + 1, ',').collect();
        if parts.len() != columns.len() + 1 { continue; }
        parts.reverse();
        let (name, values) = (parts[0], &parts[1..]);
        let value = |column: Option<usize>| column.and_then(|i| values.get(i)).copied().unwrap_or("");
        let number = |column: Option<usize>| value(column).parse::<u64>().unwrap_or(0);
        let Some((kind, endpoints)) = name.split_once(' ').filter(|(kind, _)| {
            ["tcp4", "tcp6", "udp4", "udp6", "quic4", "quic6"].contains(kind)
        }) else {
            process = match name.rsplit_once('.') {
                Some((name, pid)) if pid.parse::<u32>().is_ok() => (name.to_string(), pid.parse().unwrap_or(0)),
                _ => (name.to_string(), 0),
            };
            continue;
        };
        let ipv6 = kind.ends_with('6');
        let Some((local, remote)) = endpoints.split_once("<->") else { continue };
        let (Some(local), Some(remote)) = (endpoint(local, ipv6), endpoint(remote, ipv6)) else { continue };
        let protocol = match kind { "tcp4" => "TCP", "tcp6" => "TCP6", "udp4" => "UDP", "udp6" => "UDP6", "quic4" => "QUIC", _ => "QUIC6" };
        // An unbound UDP socket ("*:*<->*:*") has nothing to show.
        if local.ends_with(":0") && remote.ends_with(":0") && !protocol.starts_with("TCP") { continue; }
        let connected = !remote.ends_with(":0");
        let state = if protocol.starts_with("TCP") { tcp_state(value(state)) }
            else if connected { "ESTABLISHED".into() } else { "UNCONNECTED".into() };
        sockets.push(NettopSocket {
            protocol: protocol.into(), local, remote,
            interface: value(iface).into(), state,
            bytes_in: number(bytes_in), bytes_out: number(bytes_out), retransmitted: number(retx),
            rtt_us: rtt(value(rtt_avg)), process: process.0.clone(), pid: process.1,
        });
    }
    sockets
}

/// Link-level rows of "netstat -ibdn": counters plus the MTU and the MAC.
/// The Address column is empty for some links, so counters are read from the
/// right: Ipkts Ierrs Ibytes Opkts Oerrs Obytes Coll Drop.
pub fn parse_netstat_links(raw: &str) -> BTreeMap<String, (Counters, String, String)> {
    let mut links = BTreeMap::new();
    for line in raw.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 11 || !fields[2].starts_with("<Link#") { continue; }
        let tail = &fields[fields.len() - 8..];
        let values: Option<Vec<u64>> = tail.iter().map(|value| value.parse().ok()).collect();
        let Some(v) = values else { continue };
        let name = fields[0].trim_end_matches('*').to_string();
        let mac = if fields.len() >= 12 { fields[3].to_string() } else { String::new() };
        let counters = Counters {
            rx_packets: v[0], rx_errors: v[1], rx: v[2], tx_packets: v[3], tx_errors: v[4], tx: v[5],
            rx_drops: v[7], tx_drops: 0,
        };
        links.insert(name, (counters, fields[1].to_string(), mac));
    }
    links
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct IfconfigLink {
    pub state: String,
    pub mac: String,
    pub mtu: String,
    pub speed_mbps: Option<u64>,
    pub addresses: Vec<String>,
}

/// One pass over "ifconfig -a" for every interface.
pub fn parse_ifconfig(raw: &str) -> HashMap<String, IfconfigLink> {
    let mut links: HashMap<String, IfconfigLink> = HashMap::new();
    let mut current: Option<String> = None;
    for line in raw.lines() {
        if line.chars().next().is_some_and(|c| !c.is_whitespace()) {
            let Some((name, rest)) = line.split_once(':') else { continue };
            let flags = rest.split_once('<').and_then(|(_, f)| f.split_once('>')).map_or("", |(f, _)| f);
            let up = flags.split(',').any(|f| f == "UP") && flags.split(',').any(|f| f == "RUNNING");
            let mut words = rest.split_whitespace();
            let mtu = words.by_ref().skip_while(|w| *w != "mtu").nth(1).unwrap_or("").to_string();
            links.insert(name.to_string(), IfconfigLink { state: if up { "up" } else { "down" }.into(), mtu, ..Default::default() });
            current = Some(name.to_string());
            continue;
        }
        let Some(link) = current.as_ref().and_then(|name| links.get_mut(name)) else { continue };
        let line = line.trim();
        if let Some(status) = line.strip_prefix("status: ") {
            link.state = if status == "active" { "up" } else { "down" }.into();
        } else if let Some(mac) = line.strip_prefix("ether ") {
            link.mac = mac.split_whitespace().next().unwrap_or("").into();
        } else if let Some(media) = line.strip_prefix("media: ") {
            // "autoselect (1000baseT <full-duplex>)" or "10Gbase-T"
            link.speed_mbps = media.split(|c: char| c == '(' || c.is_whitespace()).find_map(|word| {
                let (digits, rest) = word.split_once("base")?;
                let (value, scale) = match digits.strip_suffix('G') { Some(d) => (d, 1000), None => (digits, 1) };
                let _ = rest;
                value.parse::<u64>().ok().map(|v| v * scale)
            });
        } else if let Some(rest) = line.strip_prefix("inet ").or_else(|| line.strip_prefix("inet6 ")) {
            if let Some(address) = rest.split_whitespace().next() {
                link.addresses.push(address.split('%').next().unwrap_or(address).to_string());
            }
        }
    }
    links
}

/// "netstat -rn -f inet": (netif, destination, gateway, flags).
pub fn parse_routes(raw: &str) -> Vec<(String, String, String, String)> {
    raw.lines().filter_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 4 || fields[0] == "Destination" || fields[0] == "Routing" || fields[0].ends_with(':') { return None; }
        let destination = if fields[0] == "default" { "0.0.0.0/0".to_string() } else { fields[0].to_string() };
        Some((fields[3].to_string(), destination, fields[1].to_string(), fields[2].to_string()))
    }).collect()
}

/// "ps -axo pid=,comm=": process id to its executable path.
pub fn parse_ps(raw: &str) -> HashMap<u32, String> {
    raw.lines().filter_map(|line| {
        let (pid, comm) = line.trim_start().split_once(' ')?;
        Some((pid.parse().ok()?, comm.trim().to_string()))
    }).collect()
}

/// The name people know a process by: the outermost app bundle, so browser
/// and Electron helpers count toward their app, or else the executable name.
/// Versioned binaries such as ".../claude/versions/2.1.3" use their tool name.
pub fn app_name(path: &str) -> String {
    let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    if let Some(bundle) = parts.iter().find_map(|part| part.strip_suffix(".app")) {
        return bundle.to_string();
    }
    let mut names = parts.iter().rev();
    let base = names.next().copied().unwrap_or(path);
    if base.starts_with(|c: char| c.is_ascii_digit()) {
        if let Some(tool) = names.find(|part| !matches!(**part, "versions" | "bin" | "libexec") && !part.starts_with(|c: char| c.is_ascii_digit())) {
            return tool.to_string();
        }
    }
    base.to_string()
}

/// The links that carry internet traffic: default routes through a gateway.
/// Interface-scoped defaults (flag I, kept on the physical link while a VPN
/// takes over) count only when there is no unscoped default.
pub fn uplinks(routes: &[(String, String, String, String)]) -> Vec<String> {
    let defaults: Vec<_> = routes.iter().filter(|r| r.1 == "0.0.0.0/0" && r.3.contains('G')).collect();
    let unscoped: Vec<String> = defaults.iter().filter(|r| !r.3.contains('I')).map(|r| r.0.clone()).collect();
    if unscoped.is_empty() { defaults.iter().map(|r| r.0.clone()).collect() } else { unscoped }
}

/// macOS hides real hardware addresses from some processes and reports this
/// placeholder instead.
pub fn redacted_mac(mac: &str) -> bool { mac == "02:00:00:00:00:00" }

#[cfg(test)]
mod tests {
    use super::*;

    const NETTOP: &str = ",interface,state,bytes_in,bytes_out,rx_dupe,rx_ooo,re-tx,rtt_avg,
launchd.1,,,7964,1508,0,0,0,,
tcp4 127.0.0.1:8021<->*:*,lo0,Listen,,,,,,,
tcp6 *.22<->*.*,,Listen,,,,,,,
udp4 *:67<->*:*,idx-29,,7964,1508,,,,,
apsd.401,,,5906,14549,0,0,0,,
tcp4 172.20.10.5:49359<->17.57.146.24:5223,en0,Established,5906,14549,0,0,0,393.34 ms,
symptomsd.500,,,0,0,0,0,0,,
udp4 *:*<->*:*,,,,,,,,,
Google Chrome He.84545,,,10171,6678,0,0,0,,
quic4 172.20.10.5:59284<->17.248.209.71:443,en0,,10171,6678,,,,603.72 ms,
identityservice.656,,,2496,2468,236,0,483,,
tcp6 fe80::1a6d:8e4f:b096:bd16%utun5.1026<->fe80::36e9:7d79:8973:3ccd%utun5.1025,utun5,Established,1239,971,0,0,483,135.28 ms,
";

    #[test]
    fn nettop_rows_carry_owner_bytes_and_rtt() {
        let rows = parse_nettop(NETTOP);
        assert_eq!(rows.len(), 6, "{rows:#?}");
        let apsd = rows.iter().find(|r| r.process == "apsd").unwrap();
        assert_eq!((apsd.pid, apsd.bytes_in, apsd.bytes_out, apsd.rtt_us), (401, 5906, 14549, 393_340));
        assert_eq!((apsd.local.as_str(), apsd.remote.as_str(), apsd.state.as_str()), ("172.20.10.5:49359", "17.57.146.24:5223", "ESTABLISHED"));
        let quic = rows.iter().find(|r| r.is_quic()).unwrap();
        assert_eq!((quic.process.as_str(), quic.pid, quic.state.as_str()), ("Google Chrome He", 84545, "ESTABLISHED"));
        let v6 = rows.iter().find(|r| r.protocol == "TCP6" && r.state == "ESTABLISHED").unwrap();
        assert_eq!(v6.local, "[fe80::1a6d:8e4f:b096:bd16]:1026");
        assert_eq!(v6.retransmitted, 483);
        let listen = rows.iter().find(|r| r.protocol == "TCP6" && r.state == "LISTEN").unwrap();
        assert_eq!((listen.local.as_str(), listen.remote.as_str()), ("[::]:22", "[::]:0"));
        assert_eq!(rows.iter().find(|r| r.protocol == "UDP").unwrap().state, "UNCONNECTED");
    }

    #[test]
    fn flows_come_from_conversations_with_stable_ids() {
        let rows = parse_nettop(NETTOP);
        let samples: Vec<_> = rows.iter().filter_map(NettopSocket::sample).collect();
        assert_eq!(samples.len(), 3);
        assert!(samples.iter().all(|s| s.state == 1));
        let again: Vec<_> = parse_nettop(NETTOP).iter().filter_map(NettopSocket::sample).map(|s| s.cookie).collect();
        assert_eq!(samples.iter().map(|s| s.cookie).collect::<Vec<_>>(), again);
        // Owners match the flow tracker's endpoint check.
        for row in rows.iter().filter(|r| r.sample().is_some()) {
            let c = row.connection();
            assert_eq!(c.local.parse::<SocketAddr>().ok(), row.sample().map(|s| s.local));
            assert_eq!(c.inode, row.sample().unwrap().inode);
        }
    }

    #[test]
    fn header_order_does_not_matter() {
        let raw = ",state,bytes_in,bytes_out,rtt_avg,\napsd.401,,5810,13981,,\ntcp4 172.20.10.5:49359<->17.57.146.24:5223,Established,5810,13981,424.44 ms,\n";
        let rows = parse_nettop(raw);
        assert_eq!((rows[0].bytes_in, rows[0].rtt_us, rows[0].state.as_str()), (5810, 424_440, "ESTABLISHED"));
        assert_eq!(rtt("12 us"), 12);
        assert_eq!(rtt("1.5 s"), 1_500_000);
    }

    #[test]
    fn netstat_links_read_counters_from_the_right() {
        let raw = "Name       Mtu   Network       Address            Ipkts Ierrs     Ibytes    Opkts Oerrs     Obytes  Coll Drop
lo0        16384 <Link#1>                        465426     0 1335555654   465426     0 1335555654     0   0
lo0        16384 127           127.0.0.1         465426     - 1335555654   465426     - 1335555654     -   -
en0        1500  <Link#14>   be:b1:32:02:70:e2 16893257     2 19417863584  7175039     1 3087494524     0   7
gif0*      1280  <Link#2>                             0     0          0        0     0          0     0   0
";
        let links = parse_netstat_links(raw);
        assert_eq!(links.len(), 3);
        let (lo, mtu, mac) = &links["lo0"];
        assert_eq!((lo.rx, lo.tx, mtu.as_str(), mac.as_str()), (1335555654, 1335555654, "16384", ""));
        let (en0, mtu, mac) = &links["en0"];
        assert_eq!((en0.rx, en0.tx, en0.rx_errors, en0.tx_errors, en0.rx_drops), (19417863584, 3087494524, 2, 1, 7));
        assert_eq!((mtu.as_str(), mac.as_str()), ("1500", "be:b1:32:02:70:e2"));
        assert!(links.contains_key("gif0"));
    }

    #[test]
    fn ifconfig_state_mtu_media_and_addresses() {
        let raw = "lo0: flags=8049<UP,LOOPBACK,RUNNING,MULTICAST> mtu 16384
\tinet 127.0.0.1 netmask 0xff000000
gif0: flags=8010<POINTOPOINT,MULTICAST> mtu 1280
en0: flags=8863<UP,BROADCAST,SMART,RUNNING,SIMPLEX,MULTICAST> mtu 1500 constrained
\tether be:b1:32:02:70:e2
\tinet6 fe80::471:1a64:b5b2:332f%en0 prefixlen 64 secured scopeid 0xe
\tinet 172.20.10.5 netmask 0xfffffff0 broadcast 172.20.10.15
\tmedia: autoselect (1000baseT <full-duplex>)
\tstatus: active
en4: flags=8863<UP,BROADCAST,SMART,RUNNING,SIMPLEX,MULTICAST> mtu 1500
\tmedia: none
\tstatus: inactive
";
        let links = parse_ifconfig(raw);
        assert_eq!(links["lo0"].state, "up");
        assert_eq!(links["gif0"].state, "down");
        let en0 = &links["en0"];
        assert_eq!((en0.state.as_str(), en0.mtu.as_str(), en0.mac.as_str(), en0.speed_mbps), ("up", "1500", "be:b1:32:02:70:e2", Some(1000)));
        assert_eq!(en0.addresses, ["fe80::471:1a64:b5b2:332f", "172.20.10.5"]);
        assert_eq!(links["en4"].state, "down");
    }

    #[test]
    fn app_names_group_helpers_under_their_bundle() {
        assert_eq!(app_name("/Applications/Google Chrome.app/Contents/Frameworks/Google Chrome Framework.framework/Versions/1/Helpers/Google Chrome Helper.app/Contents/MacOS/Google Chrome Helper"), "Google Chrome");
        assert_eq!(app_name("/usr/sbin/mDNSResponder"), "mDNSResponder");
        assert_eq!(app_name("/Users/me/.local/share/claude/versions/2.1.336"), "claude");
        assert_eq!(app_name("kiri"), "kiri");
        let ps = parse_ps("    1 /sbin/launchd\n84545 /Applications/Google Chrome.app/Contents/MacOS/Google Chrome Helper\n");
        assert_eq!(ps[&84545], "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome Helper");
    }

    #[test]
    fn routes_use_the_netif_column() {
        let raw = "Routing tables\n\nInternet:\nDestination        Gateway            Flags               Netif Expire\ndefault            172.20.10.1        UGScg                 en0       \ndefault            link#27            UCSIg           bridge100      !\n";
        let routes = parse_routes(raw);
        assert_eq!(routes[0], ("en0".into(), "0.0.0.0/0".into(), "172.20.10.1".into(), "UGScg".into()));
        assert_eq!(routes[1].0, "bridge100");
        assert_eq!(uplinks(&routes), ["en0"]);
        // A full-tunnel VPN: the tunnel holds the unscoped default, en0 keeps a scoped one.
        let vpn = parse_routes("default            10.8.0.1           UGScg               utun4
default            192.168.1.1        UGScIg                en0
");
        assert_eq!(uplinks(&vpn), ["utun4"]);
        let scoped_only = parse_routes("default            192.168.1.1        UGScIg                en0
");
        assert_eq!(uplinks(&scoped_only), ["en0"]);
    }
}
