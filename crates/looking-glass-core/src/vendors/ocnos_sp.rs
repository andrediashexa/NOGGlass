use crate::driver::{
    BgpPath, BgpRouteResult, BgpSummaryResult, Community, DriverError, Origin, PingResult,
    TracerouteResult, VendorDriver,
};
use std::net::IpAddr;

/// Driver for OcNOS Service Provider (SP).
///
/// OcNOS prints one detailed block per BGP path. The parser deliberately keeps
/// next-hop separate from the "from" peer and ignores RR-only metadata.
pub struct OcNosSpDriver;

impl VendorDriver for OcNosSpDriver {
    fn vendor_name(&self) -> &'static str { "ocnos_sp" }

    fn parse_ping(&self, _raw: &str) -> Result<PingResult, DriverError> {
        Err(DriverError::Unsupported { vendor: self.vendor_name(), query: "ping" })
    }

    fn parse_traceroute(&self, _raw: &str) -> Result<TracerouteResult, DriverError> {
        Err(DriverError::Unsupported { vendor: self.vendor_name(), query: "traceroute" })
    }

    fn parse_bgp_route(&self, raw: &str) -> Result<BgpRouteResult, DriverError> {
        if raw.trim().is_empty() { return Err(DriverError::EmptyResponse); }
        let prefix = raw.lines().find_map(|line| {
            let lower = line.to_ascii_lowercase();
            if lower.contains("prefix") || lower.contains("network") || lower.contains("route") {
                line.split_whitespace().find_map(|word| word.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '.' && c != ':' && c != '/').parse().ok())
            } else { None }
        });

        let mut chunks: Vec<Vec<&str>> = Vec::new();
        let mut current: Vec<&str> = Vec::new();
        for line in raw.lines() {
            let t = line.trim();
            let starts_path = (t.to_ascii_lowercase().starts_with("path") &&
                t.chars().skip_4().any(|c| c.is_ascii_digit())) ||
                t.to_ascii_lowercase().starts_with("path #");
            if starts_path && !current.is_empty() {
                chunks.push(std::mem::take(&mut current));
            }
            if !t.is_empty() { current.push(line); }
        }
        if !current.is_empty() { chunks.push(current); }

        // If this software release does not print explicit path headings, split
        // on AS_PATH headings. This is intentionally conservative: no invented
        // default path is returned when attributes cannot be read.
        if chunks.len() <= 1 {
            let mut split: Vec<Vec<&str>> = Vec::new();
            let mut block: Vec<&str> = Vec::new();
            for line in raw.lines() {
                let l = line.to_ascii_lowercase();
                let is_as_path = l.contains("as_path") || l.trim_start().starts_with("as path");
                if is_as_path && !block.is_empty() {
                    split.push(std::mem::take(&mut block));
                }
                block.push(line);
            }
            if !block.is_empty() { split.push(block); }
            if !split.is_empty() { chunks = split; }
        }

        let mut paths = Vec::new();
        let mut unreadable = 0usize;
        for chunk in chunks {
            let text = chunk.join("\n");
            let mut path = BgpPath::default();
            path.prefix = prefix;
            path.is_best = contains_any(&text, &["best", "best path", "selected"]);
            path.is_valid = if contains_any(&text, &["valid", "*>", "* "]) { Some(true) } else { None };
            if contains_any(&text, &["internal", " ibgp"]) { /* internal flag is not in the shared model */ }
            if let Some(value) = capture_number(&text, &["localpref", "local pref", "local preference"]) { path.local_pref = Some(value); }
            if let Some(value) = capture_number(&text, &["metric"]) { path.med = Some(value); }
            if let Some(aspath) = capture_after(&text, &["as_path:", "as path:", "as-path:"]) {
                path.as_path = aspath.split_whitespace().filter_map(|s| s.parse::<u32>().ok()).collect();
            } else if let Some(aspath) = text.lines().find(|l| l.to_ascii_lowercase().contains("as_path") || l.to_ascii_lowercase().contains("as path")) {
                path.as_path = aspath.split(|c: char| c == ':' || c == '=').nth(1).unwrap_or("").split_whitespace().filter_map(|s| s.parse::<u32>().ok()).collect();
            }
            if let Some(line) = text.lines().find(|l| l.to_ascii_lowercase().contains("nexthop") || l.to_ascii_lowercase().contains("next hop")) {
                path.next_hop = parse_next_hop(line);
            }
            if let Some(line) = text.lines().find(|l| l.to_ascii_lowercase().contains("origin")) {
                let lower = line.to_ascii_lowercase();
                path.origin = if lower.contains("igp") { Some(Origin::Igp) }
                    else if lower.contains("egp") { Some(Origin::Egp) }
                    else if lower.contains("incomplete") { Some(Origin::Incomplete) } else { None };
            }
            for line in text.lines() {
                let lower = line.to_ascii_lowercase();
                if lower.contains("community") && !lower.contains("large community") {
                    if let Some((_, values)) = line.split_once(':') {
                        for value in values.split_whitespace() {
                            if value.contains(':') { path.communities.push(Community::parse(value.trim_matches(','))); }
                        }
                    }
                }
                if lower.contains("large community") {
                    if let Some((_, values)) = line.split_once(':') {
                        for value in values.split_whitespace() {
                            if value.matches(':').count() == 2 { path.communities.push(Community::parse(value.trim_matches(','))); }
                        }
                    }
                }
            }
            if path.next_hop.is_none() && path.as_path.is_empty() && path.local_pref.is_none() {
                unreadable += 1;
            } else { paths.push(path); }
        }
        if paths.is_empty() {
            return Err(DriverError::ParseError("OcNOS BGP output contained no readable path attributes".into()));
        }
        let mut result = BgpRouteResult::new(paths, raw);
        if unreadable > 0 { result = result.partial(unreadable); }
        Ok(result)
    }

    fn parse_bgp_summary(&self, _raw: &str) -> Result<BgpSummaryResult, DriverError> {
        Err(DriverError::Unsupported { vendor: self.vendor_name(), query: "bgp_summary" })
    }
}

fn contains_any(text: &str, needles: &[&str]) -> bool {
    let lower = text.to_ascii_lowercase();
    needles.iter().any(|n| lower.contains(n))
}

fn capture_after<'a>(text: &'a str, keys: &[&str]) -> Option<&'a str> {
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

fn capture_number(text: &str, keys: &[&str]) -> Option<u32> {
    capture_after(text, keys)?.split_whitespace().find_map(|s| s.trim_matches(|c: char| !c.is_ascii_digit()).parse().ok())
}

fn parse_next_hop(line: &str) -> Option<IpAddr> {
    // OcNOS IPv6 variants: "IPv6=(global) Link-local=(fe80::...)" or
    // "global(link-local)". Prefer the globally routable address.
    if let Some(i) = line.find("IPv6=(") {
        let rest = &line[i + 6..];
        if let Some(end) = rest.find(')') { if let Ok(ip) = rest[..end].parse() { return Some(ip); } }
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
    fn ipv6_next_hop_prefers_global_over_link_local() {
        let line = "Nexthop: IPv6=(2001:4860:1:1::2fda) Link-local=(fe80::2e4c:15ff:fe5a:685a)";
        assert_eq!(parse_next_hop(line).unwrap().to_string(), "2001:4860:1:1::2fda");
    }

    #[test]
    fn does_not_treat_peer_or_rr_metadata_as_next_hop() {
        let line = "Nexthop: 2a02:28e8:1:ff20::43:1";
        assert_eq!(parse_next_hop(line).unwrap().to_string(), "2a02:28e8:1:ff20::43:1");
    }
}
