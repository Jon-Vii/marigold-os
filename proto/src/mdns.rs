//! Minimal allocation-free RFC 6762 mDNS A-record responder for `marigold.local`.
//!
//! Sans-IO: parses incoming UDP packets on `224.0.0.251:5353` and encodes
//! authoritative A-record responses into caller-owned byte buffers. The
//! firmware's wifi task owns the multicast UDP socket; host tests drive
//! everything here with byte slices.

/// Standard mDNS IPv4 multicast address (`224.0.0.251`).
pub const MDNS_MULTICAST_IP: [u8; 4] = [224, 0, 0, 251];
/// Standard mDNS UDP port (`5353`).
pub const MDNS_PORT: u16 = 5353;
/// Hostname advertised on the local network.
pub const MDNS_HOSTNAME: &str = "marigold.local";

/// Wire-encoded QNAME for `marigold.local` (`\x08marigold\x05local\x00`).
const TARGET_LABELS: [&[u8]; 2] = [b"marigold", b"local"];
const WIRE_NAME: [u8; 16] = [
    8, b'm', b'a', b'r', b'i', b'g', b'o', b'l', b'd', 5, b'l', b'o', b'c', b'a', b'l', 0,
];

/// Exact byte length of a standard mDNS A-record response (no question echo):
/// 12-byte header + 16-byte wire name + 10-byte RR fixed fields + 4-byte IPv4.
pub const MDNS_RESPONSE_LEN: usize = 12 + WIRE_NAME.len() + 10 + 4;
/// Buffer size large enough for both standard mDNS responses and legacy
/// unicast responses that echo the question section.
pub const MDNS_MAX_REPLY_LEN: usize = 12 + (WIRE_NAME.len() + 4) + (2 + 10 + 4);

const DNS_HEADER_LEN: usize = 12;
const QTYPE_A: u16 = 1;
const QTYPE_ANY: u16 = 255;
const CLASS_IN: u16 = 1;
const CLASS_ANY: u16 = 255;
/// RFC 6762 §5.4 unicast-response desired flag in QCLASS.
const QCLASS_QU_MASK: u16 = 0x8000;
/// RFC 6762 §10.2 cache-flush flag in answer CLASS.
const CLASS_CACHE_FLUSH: u16 = 0x8000;
/// RFC 6762 §10 recommended host-record TTL (120 seconds).
const MDNS_TTL_SECS: u32 = 120;
/// RFC 6762 §6.7 maximum TTL for legacy unicast replies (10 seconds).
const LEGACY_TTL_SECS: u32 = 10;
const MAX_POINTER_JUMPS: usize = 16;

/// Where a generated mDNS reply should be transmitted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplyTarget {
    /// Standard mDNS multicast to `224.0.0.251:5353`.
    Multicast,
    /// Unicast back to the requester's source address and port (QU bit or
    /// legacy unicast query from a non-5353 source port).
    Unicast,
}

/// Encoded mDNS reply ready to transmit on the UDP socket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MdnsReply {
    pub len: usize,
    pub target: ReplyTarget,
}

/// Build an unsolicited RFC 6762 §8.3 A-record announcement for `marigold.local`.
pub fn encode_announcement(ip: [u8; 4], out: &mut [u8]) -> Option<usize> {
    encode_standard_response(ip, out)
}

/// Inspect one received UDP packet on port 5353 and encode an authoritative
/// `marigold.local` A-record reply if any question asks for it.
///
/// `src_port` distinguishes standard mDNS queries (`5353`) from legacy unicast
/// queries (RFC 6762 §6.7, non-5353 port, which expect the query ID, echoed
/// question, cleared cache-flush bit, and <=10 s TTL).
pub fn handle_query(
    packet: &[u8],
    src_port: u16,
    ip: [u8; 4],
    out: &mut [u8],
) -> Option<MdnsReply> {
    if packet.len() < DNS_HEADER_LEN {
        return None;
    }
    // Must be a standard query (QR = 0, OPCODE = 0).
    if packet[2] & 0xF8 != 0 {
        return None;
    }
    let qdcount = u16::from_be_bytes([packet[4], packet[5]]);
    if qdcount == 0 {
        return None;
    }

    let mut offset = DNS_HEADER_LEN;
    let mut matched = false;
    let mut unicast_desired = false;
    let mut matched_qtype = QTYPE_A;
    let mut matched_qclass = CLASS_IN;

    for _ in 0..qdcount {
        let (matches_name, next_offset) = match_name(packet, offset)?;
        offset = next_offset;
        if offset + 4 > packet.len() {
            return None;
        }
        let qtype = u16::from_be_bytes([packet[offset], packet[offset + 1]]);
        let raw_qclass = u16::from_be_bytes([packet[offset + 2], packet[offset + 3]]);
        offset += 4;

        let qclass = raw_qclass & !QCLASS_QU_MASK;
        if matches_name
            && (qtype == QTYPE_A || qtype == QTYPE_ANY)
            && (qclass == CLASS_IN || qclass == CLASS_ANY)
        {
            matched = true;
            unicast_desired |= (raw_qclass & QCLASS_QU_MASK) != 0;
            matched_qtype = qtype;
            matched_qclass = qclass;
        }
    }

    if !matched {
        return None;
    }

    if src_port != MDNS_PORT {
        let id = u16::from_be_bytes([packet[0], packet[1]]);
        let len = encode_legacy_response(id, matched_qtype, matched_qclass, ip, out)?;
        return Some(MdnsReply {
            len,
            target: ReplyTarget::Unicast,
        });
    }

    let len = encode_standard_response(ip, out)?;
    Some(MdnsReply {
        len,
        target: if unicast_desired {
            ReplyTarget::Unicast
        } else {
            ReplyTarget::Multicast
        },
    })
}

/// Encode a standard RFC 6762 mDNS A-record response (ID = 0, QDCOUNT = 0,
/// ANCOUNT = 1, cache-flush bit set, TTL = 120 s).
fn encode_standard_response(ip: [u8; 4], out: &mut [u8]) -> Option<usize> {
    if out.len() < MDNS_RESPONSE_LEN {
        return None;
    }
    out[..DNS_HEADER_LEN].fill(0);
    out[2] = 0x84; // QR = 1, AA = 1
    out[7] = 1; // ANCOUNT = 1

    let mut at = DNS_HEADER_LEN;
    out[at..at + WIRE_NAME.len()].copy_from_slice(&WIRE_NAME);
    at += WIRE_NAME.len();
    out[at..at + 2].copy_from_slice(&QTYPE_A.to_be_bytes());
    out[at + 2..at + 4].copy_from_slice(&(CLASS_IN | CLASS_CACHE_FLUSH).to_be_bytes());
    out[at + 4..at + 8].copy_from_slice(&MDNS_TTL_SECS.to_be_bytes());
    out[at + 8..at + 10].copy_from_slice(&4u16.to_be_bytes());
    out[at + 10..at + 14].copy_from_slice(&ip);
    at += 14;
    Some(at)
}

/// Encode a legacy unicast response per RFC 6762 §6.7: preserves query ID,
/// echoes the matching question, clears the cache-flush bit, caps TTL at 10 s.
fn encode_legacy_response(
    id: u16,
    qtype: u16,
    qclass: u16,
    ip: [u8; 4],
    out: &mut [u8],
) -> Option<usize> {
    let total = DNS_HEADER_LEN + WIRE_NAME.len() + 4 + 16;
    if out.len() < total {
        return None;
    }
    out[..DNS_HEADER_LEN].fill(0);
    out[0..2].copy_from_slice(&id.to_be_bytes());
    out[2] = 0x84; // QR = 1, AA = 1
    out[5] = 1; // QDCOUNT = 1
    out[7] = 1; // ANCOUNT = 1

    let mut at = DNS_HEADER_LEN;
    out[at..at + WIRE_NAME.len()].copy_from_slice(&WIRE_NAME);
    at += WIRE_NAME.len();
    out[at..at + 2].copy_from_slice(&qtype.to_be_bytes());
    out[at + 2..at + 4].copy_from_slice(&qclass.to_be_bytes());
    at += 4;

    // Answer uses a compression pointer to the echoed question name at offset 12.
    out[at] = 0xC0;
    out[at + 1] = DNS_HEADER_LEN as u8;
    out[at + 2..at + 4].copy_from_slice(&QTYPE_A.to_be_bytes());
    out[at + 4..at + 6].copy_from_slice(&CLASS_IN.to_be_bytes());
    out[at + 6..at + 10].copy_from_slice(&LEGACY_TTL_SECS.to_be_bytes());
    out[at + 10..at + 12].copy_from_slice(&4u16.to_be_bytes());
    out[at + 12..at + 16].copy_from_slice(&ip);
    at += 16;
    Some(at)
}

/// Walk a DNS wire name starting at `start` (supporting RFC 1035 compression
/// pointers), returning `(matches_marigold_local, offset_after_wire_name)`.
fn match_name(packet: &[u8], start: usize) -> Option<(bool, usize)> {
    let mut pos = start;
    let mut after_name = None;
    let mut label_index = 0usize;
    let mut matches = true;
    let mut jumps = 0usize;

    loop {
        let len_byte = *packet.get(pos)?;
        if len_byte == 0 {
            let end = after_name.unwrap_or(pos + 1);
            return Some((matches && label_index == TARGET_LABELS.len(), end));
        }
        match len_byte & 0xC0 {
            0x00 => {
                let len = usize::from(len_byte);
                let label = packet.get(pos + 1..pos + 1 + len)?;
                if label_index < TARGET_LABELS.len() {
                    matches &= label.eq_ignore_ascii_case(TARGET_LABELS[label_index]);
                } else {
                    matches = false;
                }
                label_index += 1;
                pos += 1 + len;
            }
            0xC0 => {
                let lo = *packet.get(pos + 1)?;
                let target = (usize::from(len_byte & 0x3F) << 8) | usize::from(lo);
                if target >= packet.len() || jumps >= MAX_POINTER_JUMPS {
                    return None;
                }
                if after_name.is_none() {
                    after_name = Some(pos + 2);
                }
                pos = target;
                jumps += 1;
            }
            _ => return None, // reserved label type
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;

    const IP: [u8; 4] = [192, 168, 1, 42];

    fn query_packet(id: u16, questions: &[(&[&str], u16, u16)]) -> std::vec::Vec<u8> {
        let mut pkt = std::vec![0u8; 12];
        pkt[0..2].copy_from_slice(&id.to_be_bytes());
        pkt[4..6].copy_from_slice(&(questions.len() as u16).to_be_bytes());
        for (labels, qtype, qclass) in questions {
            for label in *labels {
                pkt.push(label.len() as u8);
                pkt.extend_from_slice(label.as_bytes());
            }
            pkt.push(0);
            pkt.extend_from_slice(&qtype.to_be_bytes());
            pkt.extend_from_slice(&qclass.to_be_bytes());
        }
        pkt
    }

    #[test]
    fn answers_standard_multicast_a_query_case_insensitively() {
        let pkt = query_packet(0, &[(&["MariGold", "LOCAL"], QTYPE_A, CLASS_IN)]);
        let mut out = [0u8; MDNS_MAX_REPLY_LEN];
        let reply = handle_query(&pkt, MDNS_PORT, IP, &mut out).unwrap();
        assert_eq!(reply.target, ReplyTarget::Multicast);
        assert_eq!(reply.len, MDNS_RESPONSE_LEN);

        let wire = &out[..reply.len];
        assert_eq!(&wire[0..2], &[0, 0]); // ID = 0
        assert_eq!(&wire[2..4], &[0x84, 0x00]); // QR + AA
        assert_eq!(&wire[4..6], &[0, 0]); // QDCOUNT = 0
        assert_eq!(&wire[6..8], &[0, 1]); // ANCOUNT = 1
        assert_eq!(&wire[12..28], &WIRE_NAME);
        assert_eq!(&wire[28..30], &QTYPE_A.to_be_bytes());
        assert_eq!(&wire[30..32], &(CLASS_IN | CLASS_CACHE_FLUSH).to_be_bytes());
        assert_eq!(&wire[32..36], &MDNS_TTL_SECS.to_be_bytes());
        assert_eq!(&wire[36..38], &4u16.to_be_bytes());
        assert_eq!(&wire[38..42], &IP);
    }

    #[test]
    fn respects_qu_unicast_bit_and_any_qtype() {
        let pkt = query_packet(
            0,
            &[(&["marigold", "local"], QTYPE_ANY, CLASS_IN | QCLASS_QU_MASK)],
        );
        let mut out = [0u8; MDNS_MAX_REPLY_LEN];
        let reply = handle_query(&pkt, MDNS_PORT, IP, &mut out).unwrap();
        assert_eq!(reply.target, ReplyTarget::Unicast);
        assert_eq!(reply.len, MDNS_RESPONSE_LEN);
        assert_eq!(&out[reply.len - 4..reply.len], &IP);
    }

    #[test]
    fn handles_multi_question_packet_with_compressed_local_suffix() {
        // Question 1: other.local A (offset 12: \x05other\x05local\x00)
        // ".local\0" starts at offset 12 + 6 = 18.
        // Question 2: marigold + pointer to offset 18, A, IN.
        let mut pkt = std::vec![0u8; 12];
        pkt[5] = 2; // QDCOUNT = 2
        pkt.extend_from_slice(b"\x05other\x05local\x00");
        pkt.extend_from_slice(&QTYPE_A.to_be_bytes());
        pkt.extend_from_slice(&CLASS_IN.to_be_bytes());
        pkt.extend_from_slice(b"\x08marigold\xC0\x12");
        pkt.extend_from_slice(&QTYPE_A.to_be_bytes());
        pkt.extend_from_slice(&CLASS_IN.to_be_bytes());

        let mut out = [0u8; MDNS_MAX_REPLY_LEN];
        let reply = handle_query(&pkt, MDNS_PORT, IP, &mut out).unwrap();
        assert_eq!(reply.target, ReplyTarget::Multicast);
        assert_eq!(&out[reply.len - 4..reply.len], &IP);
    }

    #[test]
    fn answers_legacy_unicast_query_with_id_echoed_question_and_short_ttl() {
        let pkt = query_packet(0xABCD, &[(&["marigold", "local"], QTYPE_A, CLASS_IN)]);
        let mut out = [0u8; MDNS_MAX_REPLY_LEN];
        let reply = handle_query(&pkt, 54321, IP, &mut out).unwrap();
        assert_eq!(reply.target, ReplyTarget::Unicast);
        let wire = &out[..reply.len];
        assert_eq!(&wire[0..2], &[0xAB, 0xCD]);
        assert_eq!(&wire[4..6], &[0, 1]); // QDCOUNT = 1
        assert_eq!(&wire[6..8], &[0, 1]); // ANCOUNT = 1
                                          // Answer CLASS has cache-flush bit cleared and TTL == 10 s.
        let ans = &wire[reply.len - 16..];
        assert_eq!(&ans[0..2], &[0xC0, 0x0C]);
        assert_eq!(&ans[4..6], &CLASS_IN.to_be_bytes());
        assert_eq!(&ans[6..10], &LEGACY_TTL_SECS.to_be_bytes());
        assert_eq!(&ans[12..16], &IP);
    }

    #[test]
    fn ignores_responses_aaaa_and_other_hosts() {
        let mut out = [0u8; MDNS_MAX_REPLY_LEN];

        // AAAA query for marigold.local -> ignored (no negative answers).
        let aaaa = query_packet(0, &[(&["marigold", "local"], 28, CLASS_IN)]);
        assert_eq!(handle_query(&aaaa, MDNS_PORT, IP, &mut out), None);

        // Other hostname -> ignored.
        let other = query_packet(0, &[(&["printer", "local"], QTYPE_A, CLASS_IN)]);
        assert_eq!(handle_query(&other, MDNS_PORT, IP, &mut out), None);

        // Response packet (QR = 1) -> ignored.
        let mut resp = query_packet(0, &[(&["marigold", "local"], QTYPE_A, CLASS_IN)]);
        resp[2] = 0x84;
        assert_eq!(handle_query(&resp, MDNS_PORT, IP, &mut out), None);

        // Subdomain -> ignored.
        let sub = query_packet(0, &[(&["www", "marigold", "local"], QTYPE_A, CLASS_IN)]);
        assert_eq!(handle_query(&sub, MDNS_PORT, IP, &mut out), None);
    }

    #[test]
    fn rejects_malformed_packets_and_compression_loops_safely() {
        let mut out = [0u8; MDNS_MAX_REPLY_LEN];
        assert_eq!(handle_query(&[], MDNS_PORT, IP, &mut out), None);
        assert_eq!(handle_query(&[0u8; 11], MDNS_PORT, IP, &mut out), None);

        // Self-referential compression pointer at offset 12 -> 12.
        let mut loop_pkt = std::vec![0u8; 12];
        loop_pkt[5] = 1;
        loop_pkt.extend_from_slice(&[0xC0, 0x0C, 0, 1, 0, 1]);
        assert_eq!(handle_query(&loop_pkt, MDNS_PORT, IP, &mut out), None);

        // Truncated before QCLASS.
        let full = query_packet(0, &[(&["marigold", "local"], QTYPE_A, CLASS_IN)]);
        for cut in 12..full.len() {
            assert_eq!(handle_query(&full[..cut], MDNS_PORT, IP, &mut out), None);
        }
    }

    #[test]
    fn encodes_unsolicited_announcement() {
        let mut out = [0u8; MDNS_RESPONSE_LEN];
        let len = encode_announcement([10, 0, 0, 7], &mut out).unwrap();
        assert_eq!(len, MDNS_RESPONSE_LEN);
        assert_eq!(&out[len - 4..], &[10, 0, 0, 7]);
        assert_eq!(encode_announcement([10, 0, 0, 7], &mut out[..10]), None);
    }
}
