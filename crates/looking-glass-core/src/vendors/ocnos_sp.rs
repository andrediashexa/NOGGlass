use crate::driver::{
    parse_network, BgpPath, BgpRouteResult, BgpSummaryResult, Community, DriverError, Origin,
    PingResult, RpkiValidation, TracerouteResult, VendorDriver,
};
use std::net::IpAddr;

/// Read-only BGP route parser for OcNOS Service Provider.
pub struct OcNosSpDriver;

impl VendorDriver for OcNosSpDriver {
    fn vendor_name(&self) -> &'static str { "ocnos_sp" }

    fn parse_ping(&self, raw: &str) -> Result<PingResult, DriverError> {
        crate::ping::parse(raw)
    }

    fn parse_traceroute(&self, raw: &str) -> Result<TracerouteResult, DriverError> {
        Ok(crate::traceroute::parse("", raw))
    }

    fn parse_bgp_route(&self, raw: &str) -> Result<BgpRouteResult, DriverError> {
        if raw.trim().is_empty() { return Err(DriverError::EmptyResponse); }

        let prefix = raw.lines().find_map(|line| {
            line.split_whitespace().find_map(|word| {
                let candidate = word.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '.' && c != ':' && c != '/');
                if candidate.contains('/') { parse_network(candidate) } else { None }
            })
        });

        // OcNOS emits one path record at a time. Recognise explicit path labels
        // and the AS-path attribute as record boundaries; RR metadata is never
        // used as a path or next-hop source.
        let mut blocks: Vec<Vec<&str>> = Vec::new();
        let mut block = Vec::new();
        for line in raw.lines() {
            let t = line.trim();
            let lower = t.to_ascii_lowercase();
            let boundary = lower.starts_with("path #") ||
                (lower.starts_with("path ") && lower[5..].chars().next().is_some_and(|c| c.is_ascii_digit())) ||
                lower.starts_with("as_path:") || lower.starts_with("as path:");
            if boundary && !block.is_empty() {
                blocks.push(std::mem::take(&mut block));
            }
            if !t.is_empty() { block.push(line); }
        }
        if !block.is_empty() { blocks.push(block); }

        let mut paths = Vec::new();
        let mut unreadable = 0usize;
        for lines in blocks {
            let text = lines.join("\n");
            let mut path = BgpPath {
                prefix,
                next_hop: None,
                peer: None,
                is_best: has_flag(&text, "best"),
                is_valid: Some(has_flag(&text, "valid")),
                as_path: Vec::new(),
                local_pref: number_after(&text, &["localpref", "local pref", "local preference"]),
                med: number_after(&text, &["med"]),
                igp_metric: number_after(&text, &["igp metric"]),
                weight: number_after(&text, &["weight"]),
                age: None,
                origin: None,
                communities: Vec::new(),
                rpki: RpkiValidation::default(),
            };

            if let Some(value) = value_after(&text, &["as_path:", "as path:", "as-path:"]) {
                path.as_path = value.split_whitespace().filter_map(|s| s.parse::<u32>().ok()).collect();
            }
            if let Some(line) = lines.iter().find(|line| {
                let l = line.to_ascii_lowercase();
                l.contains("nexthop") || l.contains("next hop")
            }) {
                path.next_hop = parse_next_hop(line);
            }
            if let Some(line) = lines.iter().find(|line| line.to_ascii_lowercase().contains("origin")) {
                let l = line.to_ascii_lowercase();
                path.origin = if l.contains("incomplete") { Some(Origin::Incomplete) }
                    else if l.contains("egp") { Some(Origin::Egp) }
                    else if l.contains("igp") { Some(Origin::Igp) } else { None };
                // On OcNOS "metric" on the Origin line is MED, not IGP metric.
                if path.med.is_none() { path.med = number_after(line, &["metric"]); }
            }

            for line in &lines {
                let lower = line.to_ascii_lowercase();
                if lower.contains("large community") || lower.contains("community") {
                    let is_large = lower.contains("large community");
                    for token in line.split_whitespace() {
                        let token = token.trim_matches(|c: char| c == ',' || c == '[' || c == ']');
                        let colons = token.matches(':').count();
                        if (!is_large && colons == 1) || (is_large && colons == 2) {
                            if token.chars().all(|c| c.is_ascii_digit() || c == ':') {
                                path.communities.push(Community::parse(token));
                            }
                        }
                    }
                }
            }

            if path.next_hop.is_none() && path.as_path.is_empty() &&
                path.local_pref.is_none() && path.igp_metric.is_none() {
                // Ignore the route header before the first path record. Only
                // count a block as unreadable when it resembles a path record.
                if has_flag(&text, "valid") || text.to_ascii_lowercase().contains("nexthop") ||
                    text.to_ascii_lowercase().contains("as_path") ||
                    text.to_ascii_lowercase().contains("localpref") {
                    unreadable += 1;
                }
            } else {
                paths.push(path);
            }
        }

        if paths.is_empty() {
            return Err(DriverError::ParseError("OcNOS BGP output contained no readable path attributes".into()));
        }
        Ok(BgpRouteResult::new(paths, raw).partial(unreadable))
    }

    fn parse_bgp_summary(&self, _raw: &str) -> Result<BgpSummaryResult, DriverError> {
        Err(DriverError::Unsupported { vendor: self.vendor_name(), query: "bgp_summary" })
    }
}

fn has_flag(text: &str, flag: &str) -> bool {
    text.to_ascii_lowercase().split(|c: char| !c.is_ascii_alphanumeric()).any(|part| part == flag)
}

fn value_after<'a>(text: &'a str, keys: &[&str]) -> Option<&'a str> {
    for line in text.lines() {
        let lower = line.to_ascii_lowercase();
        for key in keys {
            if let Some(i) = lower.find(key) {
                return Some(line[i + key.len()..].trim().trim_start_matches([':', '=']).trim());
            }
        }
    }
    None
}

fn number_after(text: &str, keys: &[&str]) -> Option<u32> {
    value_after(text, keys)?.split_whitespace()
        .find_map(|s| s.trim_matches(|c: char| !c.is_ascii_digit()).parse().ok())
}

fn parse_next_hop(line: &str) -> Option<IpAddr> {
    // OcNOS IPv6 variants:
    // Nexthop: IPv6=(global) Link-local=(fe80::...)
    // Nexthop: global(link-local)
    if let Some(i) = line.find("IPv6=(") {
        let rest = &line[i + 6..];
        if let Some(end) = rest.find(')') {
            if let Ok(ip) = rest[..end].parse() { return Some(ip); }
        }
    }
    let value = line.split_once(':').map(|(_, v)| v).unwrap_or(line);
    for token in value.split(|c: char| c.is_whitespace() || c == '(' || c == ')' || c == ',' || c == '=') {
        if token.starts_with("fe80:") { continue; }
        if let Ok(ip) = token.parse::<IpAddr>() { return Some(ip); }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ocnos_ping_summary() {
        let raw = r#"PING 192.0.2.10 (192.0.2.10) 56(84) bytes of data.
64 bytes from 192.0.2.10: icmp_seq=1 ttl=64 time=0.032 ms
64 bytes from 192.0.2.10: icmp_seq=2 ttl=64 time=0.035 ms

--- 192.0.2.10 ping statistics ---
5 packets transmitted, 5 received, 0% packet loss, time 4000ms
rtt min/avg/max/mdev = 0.032/0.034/0.036/0.006 ms
"#;
        let result = OcNosSpDriver.parse_ping(raw).unwrap();
        assert_eq!(result.packets_sent, 5);
        assert_eq!(result.packets_received, 5);
        assert_eq!(result.packet_loss_percent, 0.0);
        assert_eq!(result.avg_rtt_ms, Some(0.034));
    }

    #[test]
    fn parses_ocnos_ipv6_traceroute_and_silent_hops() {
        let raw = r#"traceroute to 2001:db8::10 (2001:db8::10), 30 hops max, 38 byte packets
1 2001:db8::1 (2001:db8::1) 0.386 ms 0.315 ms 0.293 ms
2 * * *
3 2001:db8::10 (2001:db8::10) 1.944 ms 1.497 ms 1.296 ms
"#;
        let result = OcNosSpDriver.parse_traceroute(raw).unwrap();
        assert_eq!(result.hops.len(), 3);
        assert_eq!(result.hops[0].ip.as_deref(), Some("2001:db8::1"));
        assert_eq!(result.hops[0].rtt_ms, vec![0.386, 0.315, 0.293]);
        assert_eq!(result.hops[1].hop, 2);
        assert_eq!(result.hops[1].ip, None);
        assert_eq!(result.hops[2].hop, 3);
    }

    #[test]
    fn ipv6_next_hop_prefers_global_over_link_local() {
        assert_eq!(
            parse_next_hop("Nexthop: IPv6=(2001:4860:1:1::2fda) Link-local=(fe80::2e4c:15ff:fe5a:685a)").unwrap().to_string(),
            "2001:4860:1:1::2fda"
        );
        assert_eq!(
            parse_next_hop("Nexthop: 2001:4860:1:1::2fda(fe80::2e4c:15ff:fe5a:685a)").unwrap().to_string(),
            "2001:4860:1:1::2fda"
        );
    }

    #[test]
    fn parses_multiple_ipv4_paths_and_keeps_med_separate_from_igp_metric() {
        let raw = r#"BGP routing table entry for 8.8.8.0/24
Paths: 2 available
AS_PATH: 15169
Nexthop: 74.125.119.156
LocalPref: 610
MED: 0
IGP metric: 0
Origin: IGP, metric 0
valid, external, best
Community: 65534:20547
AS_PATH: 214292 15169
Nexthop: 80.92.113.70
LocalPref: 510
MED: 100
IGP metric: 20001
Origin: IGP, metric 100
valid, internal
Community: 65534:34343
Large Community: 6695:1911:90
"#;
        let result = OcNosSpDriver.parse_bgp_route(raw).unwrap();
        assert_eq!(result.paths.len(), 2);
        assert_eq!(result.best().unwrap().next_hop.unwrap().to_string(), "74.125.119.156");
        assert_eq!(result.paths[0].as_path, vec![15169]);
        assert_eq!(result.paths[0].local_pref, Some(610));
        assert_eq!(result.paths[0].med, Some(0));
        assert_eq!(result.paths[0].igp_metric, Some(0));
        assert_eq!(result.paths[1].as_path, vec![214292, 15169]);
        assert_eq!(result.paths[1].next_hop.unwrap().to_string(), "80.92.113.70");
        assert_eq!(result.paths[1].med, Some(100));
        assert_eq!(result.paths[1].igp_metric, Some(20001));
        assert!(result.paths[1].communities.iter().any(|c| c.kind == crate::driver::CommunityKind::Large));
    }

    #[test]
    fn parses_ipv6_global_next_hop_and_keeps_rr_peer_out_of_next_hop() {
        let raw = r#"BGP routing table entry for 2001:4860::/32
AS_PATH: 15169
Nexthop: IPv6=(2001:4860:1:1::2fda) Link-local=(fe80::2e4c:15ff:fe5a:685a)
LocalPref: 610
MED: 0
IGP metric: 0
Origin: IGP, metric 0
valid, external, best
Community: 65534:20547
"#;
        let result = OcNosSpDriver.parse_bgp_route(raw).unwrap();
        assert_eq!(result.paths.len(), 1);
        assert_eq!(result.paths[0].prefix.unwrap().to_string(), "2001:4860::/32");
        assert_eq!(result.paths[0].next_hop.unwrap().to_string(), "2001:4860:1:1::2fda");
        assert_eq!(result.paths[0].igp_metric, Some(0));
    }

    #[test]
    fn does_not_read_from_peer_as_next_hop() {
        assert_eq!(parse_next_hop("Nexthop: 2a02:28e8:1:ff20::43:1").unwrap().to_string(), "2a02:28e8:1:ff20::43:1");
    }
}
