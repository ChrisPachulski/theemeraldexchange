//! The HDHomeRun UDP discovery exchange: a discover request (type 2) answered
//! with a discover reply (type 3) naming the device and its URLs.

const TYPE_DISCOVER_REQ: u16 = 0x0002;
const TYPE_DISCOVER_RPY: u16 = 0x0003;
const TAG_DEVICE_TYPE: u8 = 0x01;
const TAG_DEVICE_ID: u8 = 0x02;
const TAG_TUNER_COUNT: u8 = 0x10;
const TAG_LINEUP_URL: u8 = 0x27;
const TAG_BASE_URL: u8 = 0x2A;
const DEVICE_TYPE_TUNER: u32 = 1;
const WILDCARD: u32 = 0xFFFF_FFFF;

/// CRC-32 as Ethernet computes it.
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn tlv(out: &mut Vec<u8>, tag: u8, value: &[u8]) {
    out.push(tag);
    if value.len() < 128 {
        out.push(value.len() as u8);
    } else {
        out.push((value.len() & 0x7F) as u8 | 0x80);
        out.push((value.len() >> 7) as u8);
    }
    out.extend_from_slice(value);
}

pub fn frame(kind: u16, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 8);
    out.extend_from_slice(&kind.to_be_bytes());
    out.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    out.extend_from_slice(payload);
    let crc = crc32(&out);
    out.extend_from_slice(&crc.to_le_bytes());
    out
}

/// A tag and its value.
pub type Tlv = (u8, Vec<u8>);

/// Split a framed packet into its type and tag/value pairs. None when the
/// length or checksum is wrong.
pub fn parse(packet: &[u8]) -> Option<(u16, Vec<Tlv>)> {
    if packet.len() < 8 {
        return None;
    }
    let kind = u16::from_be_bytes([packet[0], packet[1]]);
    let len = usize::from(u16::from_be_bytes([packet[2], packet[3]]));
    if packet.len() != len + 8 {
        return None;
    }
    let (body, crc) = packet.split_at(len + 4);
    if crc32(body).to_le_bytes() != crc {
        return None;
    }
    let mut tags = Vec::new();
    let mut rest = &body[4..];
    while !rest.is_empty() {
        let tag = rest[0];
        let mut n = usize::from(*rest.get(1)?);
        let mut at = 2;
        if n & 0x80 != 0 {
            n = (n & 0x7F) | usize::from(*rest.get(2)?) << 7;
            at = 3;
        }
        tags.push((tag, rest.get(at..at + n)?.to_vec()));
        rest = &rest[at + n..];
    }
    Some((kind, tags))
}

/// A discover request for any tuner (what a client broadcasts).
pub fn request(device_id: Option<u32>) -> Vec<u8> {
    let mut payload = Vec::new();
    tlv(
        &mut payload,
        TAG_DEVICE_TYPE,
        &DEVICE_TYPE_TUNER.to_be_bytes(),
    );
    tlv(
        &mut payload,
        TAG_DEVICE_ID,
        &device_id.unwrap_or(WILDCARD).to_be_bytes(),
    );
    frame(TYPE_DISCOVER_REQ, &payload)
}

/// The reply to `packet` if it is a discover request this device answers.
pub fn reply(
    packet: &[u8],
    device_id: u32,
    tuner_count: u8,
    base_url: &str,
    lineup_url: &str,
) -> Option<Vec<u8>> {
    let (kind, tags) = parse(packet)?;
    if kind != TYPE_DISCOVER_REQ {
        return None;
    }
    let word = |tag: u8| {
        tags.iter()
            .find(|(t, _)| *t == tag)
            .and_then(|(_, v)| Some(u32::from_be_bytes(v.as_slice().try_into().ok()?)))
    };
    let type_ok = word(TAG_DEVICE_TYPE).is_none_or(|t| t == DEVICE_TYPE_TUNER || t == WILDCARD);
    let id_ok = word(TAG_DEVICE_ID).is_none_or(|id| id == WILDCARD || id == device_id);
    if !type_ok || !id_ok {
        return None;
    }
    let mut payload = Vec::new();
    tlv(
        &mut payload,
        TAG_DEVICE_TYPE,
        &DEVICE_TYPE_TUNER.to_be_bytes(),
    );
    tlv(&mut payload, TAG_DEVICE_ID, &device_id.to_be_bytes());
    tlv(&mut payload, TAG_TUNER_COUNT, &[tuner_count]);
    tlv(&mut payload, TAG_BASE_URL, base_url.as_bytes());
    tlv(&mut payload, TAG_LINEUP_URL, lineup_url.as_bytes());
    Some(frame(TYPE_DISCOVER_RPY, &payload))
}

/// What a client reads out of a discover reply.
#[derive(Debug, PartialEq)]
pub struct Found {
    pub device_id: u32,
    pub tuner_count: u8,
    pub base_url: String,
    pub lineup_url: String,
}

pub fn parse_reply(packet: &[u8]) -> Option<Found> {
    let (kind, tags) = parse(packet)?;
    if kind != TYPE_DISCOVER_RPY {
        return None;
    }
    let get = |tag: u8| tags.iter().find(|(t, _)| *t == tag).map(|(_, v)| v.clone());
    Some(Found {
        device_id: u32::from_be_bytes(get(TAG_DEVICE_ID)?.try_into().ok()?),
        tuner_count: *get(TAG_TUNER_COUNT)?.first()?,
        base_url: String::from_utf8(get(TAG_BASE_URL)?).ok()?,
        lineup_url: String::from_utf8(get(TAG_LINEUP_URL)?).ok()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc_matches_the_ethernet_check_value() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn a_wildcard_request_is_answered_and_others_are_not() {
        // The 20-byte request libhdhomerun broadcasts: tuner type, any id.
        let wire = request(None);
        assert_eq!(
            wire[..16],
            [0, 2, 0, 12, 1, 4, 0, 0, 0, 1, 2, 4, 0xFF, 0xFF, 0xFF, 0xFF]
        );
        let long = format!("http://127.0.0.1:1/{}", "x".repeat(200));
        let rpy = reply(&wire, 0x1234_5678, 3, "http://127.0.0.1:1", &long).unwrap();
        assert_eq!(
            parse_reply(&rpy).unwrap(),
            Found {
                device_id: 0x1234_5678,
                tuner_count: 3,
                base_url: "http://127.0.0.1:1".into(),
                lineup_url: long,
            }
        );
        assert!(reply(&request(Some(0x1234_5678)), 0x1234_5678, 3, "b", "l").is_some());
        assert!(reply(&request(Some(0x0BAD_0BAD)), 0x1234_5678, 3, "b", "l").is_none());
        let mut bad = wire.clone();
        *bad.last_mut().unwrap() ^= 1;
        assert!(reply(&bad, 0x1234_5678, 3, "b", "l").is_none());
        assert!(reply(&rpy, 0x1234_5678, 3, "b", "l").is_none());
    }
}
