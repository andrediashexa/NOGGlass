//! Reading BGP session summaries.
//!
//! "Which of my sessions is down" is most of why an operator opens a looking
//! glass, and it is the one question raw text answers badly: the state column
//! is in a different place on every platform, and what it prints when a session
//! is *up* is a number, not a word.
//!
//! That last point is the trap. Cisco, Huawei and Datacom print the number of
//! prefixes received where the state would go, and only print a word —
//! `Idle`, `Active`, `Connect` — when the session is **not** established. A
//! parser that looks for "Established" therefore finds it almost never, and one
//! that treats any word as a state reports healthy sessions as broken.
//!
//! So the rule here is the opposite of the obvious one: **a number in the state
//! column means the session is up**.

use crate::driver::{BgpPeerSummary, BgpSummaryResult};
use regex::Regex;
use std::sync::LazyLock;

/// The words vendors print for a session that is not established.
const DOWN_STATES: &[&str] = &[
    "idle",
    "active",
    "connect",
    "opensent",
    "openconfirm",
    "down",
    "shutdown",
    "no-neg",
    "closing",
];

/// `BGP router identifier 192.0.2.1, local AS number 65001`, and VRP's
/// `BGP local router ID : 192.0.2.1` — where the space before the colon made
/// the colon itself the value.
static ROUTER_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:BGP\s+)?(?:local\s+)?router\s+ID\s*:?\s*(?:is\s+)?(?P<id>\d[0-9a-fA-F:.]*)|identifier\s+(?P<id2>[0-9a-fA-F:.]+)",
    )
    .expect("router line regex")
});

/// `local AS number 65001`, `Local AS Number : 65001`
static LOCAL_AS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)local\s+AS(?:\s+number)?\s*:?\s*(?P<asn>\d+)").expect("local AS regex")
});

/// Reads a summary table.
///
/// The peer address is what anchors a row: a line that starts with an address
/// is a session, and anything else is a header, a banner or a total.
pub fn parse(raw: &str) -> BgpSummaryResult {
    let mut peers = Vec::new();
    let mut router_id = None;
    let mut local_as = None;

    for line in raw.lines() {
        if router_id.is_none() {
            if let Some(captures) = ROUTER_LINE.captures(line) {
                router_id = captures
                    .name("id")
                    .or_else(|| captures.name("id2"))
                    .map(|m| m.as_str().to_string());
            }
        }
        if local_as.is_none() {
            if let Some(captures) = LOCAL_AS.captures(line) {
                local_as = captures["asn"].parse().ok();
            }
        }

        if let Some(peer) = parse_peer_row(line) {
            peers.push(peer);
        }
    }

    BgpSummaryResult {
        router_id,
        local_as,
        peers,
        raw_output: raw.to_string(),
    }
}

/// Reads one session row, or `None` when the line is not one.
fn parse_peer_row(line: &str) -> Option<BgpPeerSummary> {
    let fields: Vec<&str> = line.split_whitespace().collect();
    if fields.len() < 3 {
        return None;
    }

    // A session row starts with the peer address. FRR decorates it with the
    // peer's hostname when the RFC 6790 capability is in play
    // (`name(10.0.0.1)` or `10.0.0.1(name)`, `bgp default show-hostname`);
    // parse_hop strips the decoration and the row carries the bare address.
    // The old strict parse dropped decorated rows whole — six healthy peers
    // went missing from one fabric router's summary.
    let peer_ip = crate::driver::parse_hop(fields[0])?.to_string();

    // The peer AS is the first number after the address that could be one.
    // What sits in between differs by platform: Cisco and Huawei print a
    // version column (`4`), and IOS-XR prints a speaker instance (`Spk`, `0`)
    // as well:
    //
    //   Neighbor        V          AS   ...          (IOS-XE, VRP)
    //   Neighbor        Spk    AS ...                (IOS-XR)
    //
    // Reading the first number found made every XR peer AS 0.
    let peer_as = fields[1..]
        .iter()
        .enumerate()
        .find_map(|(index, token)| {
            let value: u32 = token.parse().ok()?;
            // The version column is 4 and is always followed by the AS.
            if value == 4 && index + 2 < fields.len() {
                return None;
            }
            // AS 0 is reserved (RFC 7607) and never a peer's. A zero here is
            // a column that is not the AS — the speaker instance on IOS-XR.
            if value == 0 {
                return None;
            }
            Some(value)
        })
        .unwrap_or(0);

    // Where the state sits differs by vendor, but across all vendors (Cisco,
    // Huawei, Arista, FRR, IOS-XR), the uptime column sits directly before
    // the state and prefix columns.
    let uptime_idx = fields[1..]
        .iter()
        .position(|token| looks_like_uptime(token))
        .map(|idx| idx + 1);

    let (uptime, state, prefixes_received, prefixes_accepted) = match uptime_idx {
        Some(u_idx) => {
            let uptime = fields[u_idx].to_string();
            let after = &fields[u_idx + 1..];
            if after.is_empty() {
                (uptime, String::new(), 0, None)
            } else {
                let first = after[0];
                if is_state_word(first) {
                    let state = if first.to_ascii_lowercase().starts_with("estab") {
                        "Established".to_string()
                    } else {
                        capitalise(first)
                    };
                    let count = after
                        .get(1)
                        .and_then(|token| token.parse::<u32>().ok())
                        .unwrap_or(0);
                    let accepted = if first.to_ascii_lowercase().starts_with("estab") {
                        after.get(2).and_then(|token| token.parse::<u32>().ok())
                    } else {
                        None
                    };
                    (uptime, state, count, accepted)
                } else {
                    // One combined column: a number means the session is established
                    // and this is how many prefixes it sent (e.g. Cisco, FRR).
                    let (state, count) = match first.parse::<u32>() {
                        Ok(count) => ("Established".to_string(), count),
                        Err(_) => (first.to_string(), 0),
                    };
                    (uptime, state, count, None)
                }
            }
        }
        None => {
            let state_index = fields.iter().rposition(|field| is_state_word(field));
            let (state, count) = match state_index {
                Some(index) => {
                    let word = fields[index];
                    let state = if word.to_ascii_lowercase().starts_with("estab") {
                        "Established".to_string()
                    } else {
                        capitalise(word)
                    };
                    let count = fields
                        .get(index + 1)
                        .and_then(|token| token.parse::<u32>().ok())
                        .unwrap_or(0);
                    (state, count)
                }
                None => {
                    let last = fields.last().copied().unwrap_or_default();
                    match last.parse::<u32>() {
                        Ok(count) => ("Established".to_string(), count),
                        Err(_) => (last.to_string(), 0),
                    }
                }
            };
            let prefixes_accepted = state_index.and_then(|index| {
                if fields[index].to_ascii_lowercase().starts_with("estab") {
                    fields
                        .get(index + 2)
                        .and_then(|token| token.parse::<u32>().ok())
                } else {
                    None
                }
            });
            (String::new(), state, count, prefixes_accepted)
        }
    };

    Some(BgpPeerSummary {
        peer_ip,
        peer_as,
        state,
        uptime,
        prefixes_received,
        prefixes_accepted,
    })
}

/// Whether a field names a session state rather than a number or a duration.
fn is_state_word(field: &str) -> bool {
    let lower = field.to_ascii_lowercase();
    lower.starts_with("estab") || DOWN_STATES.iter().any(|down| lower.starts_with(down))
}

/// `01:23:45`, `2d04h`, `5w1d`, `never`.
fn looks_like_uptime(token: &str) -> bool {
    let lower = token.to_ascii_lowercase();
    if lower == "never" {
        return true;
    }
    token.contains(':')
        || (token.chars().any(|c| c.is_ascii_digit())
            && token
                .chars()
                .any(|c| matches!(c.to_ascii_lowercase(), 'd' | 'h' | 'w' | 'm' | 'y')))
}

fn capitalise(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Cisco: the state column holds a prefix count when the session is up.
    #[test]
    fn a_number_in_the_state_column_means_the_session_is_up() {
        let raw = "\
BGP router identifier 192.0.2.1, local AS number 65001
BGP table version is 42, main routing table version 42

Neighbor        V           AS MsgRcvd MsgSent   TblVer  InQ OutQ Up/Down  State/PfxRcd
192.0.2.254     4        65100   12345   12300       42    0    0 05:12:33      850000
192.0.2.253     4        65200    4321    4300       42    0    0 02:01:10          12
192.0.2.252     4        65300       0       0        0    0    0 never    Idle
";
        let result = parse(raw);
        assert_eq!(result.router_id.as_deref(), Some("192.0.2.1"));
        assert_eq!(result.local_as, Some(65001));
        assert_eq!(result.peers.len(), 3);

        let up = &result.peers[0];
        assert_eq!(up.peer_ip, "192.0.2.254");
        assert_eq!(up.peer_as, 65100);
        assert_eq!(
            up.state, "Established",
            "a prefix count in the state column means the session is up"
        );
        assert_eq!(up.prefixes_received, 850_000);
        assert_eq!(up.uptime, "05:12:33");

        let down = &result.peers[2];
        assert_eq!(down.peer_as, 65300);
        assert_eq!(down.state, "Idle");
        assert_eq!(down.prefixes_received, 0);
        assert_eq!(down.uptime, "never");
    }

    /// FRR with `bgp default show-hostname` + the RFC 6790 hostname
    /// capability decorates the summary's Neighbor column with the
    /// peer's hostname — `name(192.0.2.3)` or `192.0.2.3(name)`. The
    /// strict parse dropped those rows whole; the decoration is now
    /// stripped and the row carries the bare address.
    #[test]
    fn reads_hostname_decorated_peer_rows() {
        let raw = "\
r3.example.com(198.51.100.201)   4      65001        15      15        0    0    0 00:04:12          15        5
192.0.2.3(r1.example.com)   4      65002         0       0        0    0    0      never        Idle        0
";
        let result = parse(raw);
        assert_eq!(result.peers.len(), 2, "decorated rows must not be dropped");
        assert_eq!(result.peers[0].peer_ip, "198.51.100.201");
        assert_eq!(result.peers[0].peer_as, 65001);
        assert_eq!(result.peers[0].state, "Established");
        assert_eq!(result.peers[0].uptime, "00:04:12");
        assert_eq!(result.peers[1].peer_ip, "192.0.2.3");
        assert_eq!(result.peers[1].peer_as, 65002);
        assert_eq!(result.peers[1].state, "Idle");
    }

    /// The trap this module exists for: a parser looking for "Established"
    /// finds it on none of these rows, and would report every healthy session
    /// as broken.
    #[test]
    fn a_healthy_table_is_not_reported_as_broken() {
        let raw = "\
192.0.2.254     4        65100   12345   12300       42    0    0 05:12:33      850000
192.0.2.253     4        65200    4321    4300       42    0    0 02:01:10           7
";
        let result = parse(raw);
        assert!(
            result.peers.iter().all(|peer| peer.state == "Established"),
            "every session here is up: {:?}",
            result.peers.iter().map(|p| &p.state).collect::<Vec<_>>()
        );
    }

    /// Huawei prints the same shape with different headers.
    /// Captured from an XRv9k running IOS-XR 7.9.2 in `lab/`. XR prints a
    /// speaker instance between the neighbour and its AS, and reading the
    /// first number found made every peer AS 0 — RFC 7607 reserves that
    /// number, so it is never a peer's.
    #[test]
    fn reads_ios_xr_tables_with_their_speaker_column() {
        let raw = r#"BGP router identifier 192.0.2.1, local AS number 64499
BGP is operating in STANDALONE mode.

Process       RcvTblVer   bRIB/RIB   LabelVer  ImportVer  SendTblVer  StandbyVer
Speaker               8          8          8          8           8           0

Neighbor        Spk    AS MsgRcvd MsgSent   TblVer  InQ OutQ  Up/Down  St/PfxRcd
192.0.2.2         0 64496      14      12        8    0    0 00:09:43          4
192.0.2.6         0 64497      14      12        8    0    0 00:09:43          3
192.0.2.126       0 64511       0       0        0    0    0 00:00:00 Idle
"#;

        let result = parse(raw);

        assert_eq!(result.local_as, Some(64499));
        assert_eq!(result.peers.len(), 3);
        assert_eq!(result.peers[0].peer_as, 64496);
        assert_eq!(result.peers[0].prefixes_received, 4);
        assert_eq!(result.peers[1].peer_as, 64497);

        let down = &result.peers[2];
        assert_eq!(down.peer_as, 64511, "the down session has an AS too");
        assert_eq!(down.state, "Idle");
        assert_eq!(down.prefixes_received, 0);
    }

    #[test]
    fn reads_huawei_tables() {
        let raw = "\
 BGP local router ID : 192.0.2.1
 Local AS number : 65001
 Total number of peers : 2

  Peer            V    AS  MsgRcvd  MsgSent  OutQ  Up/Down       State  PrefRcv
  192.0.2.254     4 65100    12345    12300     0  05:12:33   Established  850000
  192.0.2.252     4 65300        0        0     0  00:00:00        Active       0
";
        let result = parse(raw);
        assert_eq!(result.router_id.as_deref(), Some("192.0.2.1"));
        assert_eq!(result.local_as, Some(65001));
        assert_eq!(result.peers.len(), 2);
        assert_eq!(result.peers[0].state, "Established");
        assert_eq!(result.peers[0].uptime, "05:12:33");
        assert_eq!(result.peers[0].prefixes_received, 850_000);
        // This assertion used to read `Established`, and passed: Huawei prints
        // State and PrefRcv as two columns, the reader took the last field as
        // the state, and `0` was read as "a number, therefore established".
        // The test was written from the documented format and locked the bug
        // in. A real NE40E is what showed it.
        assert_eq!(result.peers[1].state, "Active");
        assert_eq!(result.peers[1].prefixes_received, 0);
    }

    #[test]
    fn a_session_in_idle_is_reported_as_idle() {
        let raw =
            "192.0.2.252     4        65300       0       0        0    0    0 never    Idle\n";
        let peer = &parse(raw).peers[0];
        assert_eq!(peer.state, "Idle");
        assert_eq!(
            peer.prefixes_received, 0,
            "a session that is not up sent no prefixes"
        );
    }

    #[test]
    fn ipv6_peers_read_the_same_way() {
        let raw = "2001:db8::1   4  65100  100  100  0  0  0 01:00:00  1200\n";
        let peer = &parse(raw).peers[0];
        assert_eq!(peer.peer_ip, "2001:db8::1");
        assert_eq!(peer.peer_as, 65100);
        assert_eq!(peer.prefixes_received, 1200);
    }

    #[test]
    fn headers_and_totals_are_not_sessions() {
        let raw = "\
Neighbor        V           AS MsgRcvd MsgSent   TblVer  InQ OutQ Up/Down  State/PfxRcd
 Total number of peers : 3        Peers in established state : 2
192.0.2.254     4        65100   12345   12300       42    0    0 05:12:33      850000
";
        assert_eq!(parse(raw).peers.len(), 1);
    }

    /// An unfamiliar state is reported verbatim: an operator can look a word
    /// up, but cannot recover from a wrong guess about whether a session is up.
    #[test]
    fn an_unrecognised_state_is_passed_through() {
        let raw = "192.0.2.252  4  65300  0  0  0  0  0  00:00:00  Clearing\n";
        assert_eq!(parse(raw).peers[0].state, "Clearing");
    }

    #[test]
    fn accepted_is_absent_rather_than_copied_from_received() {
        let raw = "192.0.2.254  4  65100  1  1  0  0  0  01:00:00  500\n";
        let peer = &parse(raw).peers[0];
        assert_eq!(peer.prefixes_received, 500);
        assert_eq!(
            peer.prefixes_accepted, None,
            "claiming accepted equals received would say a filter passed everything"
        );
    }

    #[test]
    fn the_raw_output_is_preserved() {
        let raw = "192.0.2.254  4  65100  1  1  0  0  0  01:00:00  500\n";
        assert_eq!(parse(raw).raw_output, raw);
    }

    #[test]
    fn a_table_with_no_sessions_parses_to_no_peers() {
        let result = parse("% BGP not active\n");
        assert!(result.peers.is_empty());
    }
}
