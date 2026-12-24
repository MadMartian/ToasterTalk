//! The muffin format: a signed binary credential stating which room it opens,
//! optionally for which seat, and optionally until when.
//!
//! This module converts between text, bytes and fields, enforces the parsing rules
//! and computes the fingerprint. It knows nothing about keys: a parsed [`Muffin`]
//! is well formed, **not** authentic. The server's keyring decides that.
//!
//! Fields run in this order with no padding, integers big-endian:
//!
//! | Field | Bytes |
//! |---|---|
//! | Key identifier | 1 |
//! | Baked at (Unix ms) | 6 |
//! | Expiration (Unix ms, zero = never) | 6 |
//! | Room name | 1 + n |
//! | Seat name (empty = room muffin) | 1 + n |
//! | Description (empty = none) | 1 + n |
//! | Signature | 64 |

use crate::{is_valid_member_name, is_valid_room_name};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

/// Bytes of the Ed25519 signature that ends every muffin.
pub const SIGNATURE_LEN: usize = 64;

/// Text the signature covers ahead of the payload. Not stored in the muffin; a
/// later format changes it, so muffins of one version fail under another.
const SIGNING_CONTEXT: &[u8] = b"ToasterTalk muffin v1\0";

/// The longest description, in bytes: its length is stored in one byte.
pub const MAX_DESCRIPTION_BYTES: usize = u8::MAX as usize;

/// The latest time a six-byte millisecond field can hold.
pub const MAX_TIME_MS: u64 = (1 << 48) - 1;

/// Why text or bytes are not a well-formed muffin, or fields cannot make one.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum MuffinError {
    #[error("not base64url text")]
    Encoding,
    #[error("too short")]
    Truncated,
    #[error("has surplus bytes")]
    Surplus,
    #[error("room name is not valid")]
    RoomName,
    #[error("seat name is not valid")]
    SeatName,
    #[error("a description belongs to a seat: a room muffin cannot carry one")]
    DescriptionWithoutSeat,
    #[error(transparent)]
    Description(#[from] DescriptionError),
    #[error("time is out of range")]
    Time,
}

/// Why a description is refused.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DescriptionError {
    #[error("description is {0} bytes, exceeds the maximum of 255")]
    TooLong(usize),
    #[error("description must be UTF-8 without control characters or double quotes")]
    Characters,
}

/// Check a description against the rules shared by muffins and `join`: at most 255
/// bytes, no control characters, and no `"` (the management protocol cannot escape it).
pub fn check_description(text: &str) -> Result<(), DescriptionError> {
    if text.len() > MAX_DESCRIPTION_BYTES {
        Err(DescriptionError::TooLong(text.len()))
    } else if text.chars().any(|c| c.is_control() || c == '"') {
        Err(DescriptionError::Characters)
    } else {
        Ok(())
    }
}

/// The SHA-256 of a muffin's payload. Identifies the muffin without revealing its
/// signature, so it is safe to print, log and store. Text form is 64 hex digits.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Fingerprint([u8; 32]);

impl std::fmt::Display for Fingerprint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.iter().try_for_each(|b| write!(f, "{b:02x}"))
    }
}

impl std::fmt::Debug for Fingerprint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Fingerprint({self})")
    }
}

/// Text that is not a fingerprint.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("a fingerprint is 64 hexadecimal digits")]
pub struct FingerprintError;

impl std::str::FromStr for Fingerprint {
    type Err = FingerprintError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(FingerprintError);
        }
        let mut out = [0u8; 32];
        for (i, byte) in out.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).map_err(|_| FingerprintError)?;
        }
        Ok(Self(out))
    }
}

impl TryFrom<String> for Fingerprint {
    type Error = FingerprintError;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        s.parse()
    }
}

impl From<Fingerprint> for String {
    fn from(f: Fingerprint) -> Self {
        f.to_string()
    }
}

/// Everything a muffin states: all of it but the signature.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Payload {
    /// Which key signed (or is to sign) this muffin.
    pub key_id: u8,
    /// Unix milliseconds. The muffin is not valid before this time.
    pub baked_at_ms: u64,
    /// Unix milliseconds, or `None` when it never expires.
    pub expires_at_ms: Option<u64>,
    pub room: String,
    /// `None` makes this a room muffin.
    pub seat: Option<String>,
    pub description: Option<String>,
}

impl Payload {
    /// The payload's bytes, refusing any field a parser would refuse.
    pub fn encode(&self) -> Result<Vec<u8>, MuffinError> {
        let seat = self.seat.as_deref();
        let description = self.description.as_deref();
        check_names(&self.room, seat, description)?;
        if self.baked_at_ms > MAX_TIME_MS
            || self
                .expires_at_ms
                .is_some_and(|t| t == 0 || t > MAX_TIME_MS)
        {
            return Err(MuffinError::Time);
        }

        let mut out = vec![self.key_id];
        for time in [self.baked_at_ms, self.expires_at_ms.unwrap_or(0)] {
            out.extend_from_slice(&time.to_be_bytes()[2..]);
        }
        for text in [&self.room, seat.unwrap_or(""), description.unwrap_or("")] {
            // `check_names` bounds every field to 255 bytes.
            out.push(text.len() as u8);
            out.extend_from_slice(text.as_bytes());
        }
        Ok(out)
    }

    fn decode(bytes: &[u8]) -> Result<Self, MuffinError> {
        let mut rest = bytes;
        let key_id = take(&mut rest, 1)?[0];
        let baked_at_ms = take_time(&mut rest)?;
        let expires_at_ms = Some(take_time(&mut rest)?).filter(|t| *t != 0);
        let room = take_text(&mut rest)?.ok_or(MuffinError::RoomName)?;
        let seat = take_text(&mut rest)?.ok_or(MuffinError::SeatName)?;
        let description = take_text(&mut rest)?.ok_or(DescriptionError::Characters)?;
        if !rest.is_empty() {
            return Err(MuffinError::Surplus);
        }
        let seat = Some(seat).filter(|s| !s.is_empty());
        let description = Some(description).filter(|s| !s.is_empty());
        check_names(&room, seat.as_deref(), description.as_deref())?;
        Ok(Self {
            key_id,
            baked_at_ms,
            expires_at_ms,
            room,
            seat,
            description,
        })
    }
}

fn check_names(
    room: &str,
    seat: Option<&str>,
    description: Option<&str>,
) -> Result<(), MuffinError> {
    if !is_valid_room_name(room) {
        return Err(MuffinError::RoomName);
    }
    if seat.is_some_and(|s| !is_valid_member_name(s)) {
        return Err(MuffinError::SeatName);
    }
    if let Some(text) = description {
        if seat.is_none() {
            return Err(MuffinError::DescriptionWithoutSeat);
        }
        check_description(text)?;
    }
    Ok(())
}

fn take<'a>(rest: &mut &'a [u8], n: usize) -> Result<&'a [u8], MuffinError> {
    let (head, tail) = rest.split_at_checked(n).ok_or(MuffinError::Truncated)?;
    *rest = tail;
    Ok(head)
}

fn take_time(rest: &mut &[u8]) -> Result<u64, MuffinError> {
    Ok(take(rest, 6)?
        .iter()
        .fold(0, |acc, b| (acc << 8) | u64::from(*b)))
}

/// A length-prefixed text field, or `None` when its bytes are not UTF-8.
fn take_text(rest: &mut &[u8]) -> Result<Option<String>, MuffinError> {
    let len = usize::from(take(rest, 1)?[0]);
    let bytes = take(rest, len)?;
    Ok(std::str::from_utf8(bytes).ok().map(str::to_owned))
}

/// The bytes a signature covers for a given encoded payload.
pub fn signed_message(payload: &[u8]) -> Vec<u8> {
    [SIGNING_CONTEXT, payload].concat()
}

/// A well-formed muffin. Parsing does **not** make it authentic.
///
/// Credential-grade: `Debug` omits the signature, and the complete text is reachable
/// only through [`Muffin::to_text`].
#[derive(Clone, PartialEq, Eq)]
pub struct Muffin {
    payload: Payload,
    encoded: Vec<u8>,
    signature: [u8; SIGNATURE_LEN],
}

impl std::fmt::Debug for Muffin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Muffin")
            .field("payload", &self.payload)
            .finish_non_exhaustive()
    }
}

impl Muffin {
    /// Encode `payload` and attach the signature `sign` returns for the message.
    pub fn bake(
        payload: Payload,
        sign: impl FnOnce(&[u8]) -> [u8; SIGNATURE_LEN],
    ) -> Result<Self, MuffinError> {
        let encoded = payload.encode()?;
        let signature = sign(&signed_message(&encoded));
        Ok(Self {
            payload,
            encoded,
            signature,
        })
    }

    /// Parse one line of base64url text. Surrounding whitespace is ignored.
    pub fn parse(text: &str) -> Result<Self, MuffinError> {
        let bytes = URL_SAFE_NO_PAD
            .decode(text.trim())
            .map_err(|_| MuffinError::Encoding)?;
        let (encoded, signature) = bytes
            .split_last_chunk::<SIGNATURE_LEN>()
            .ok_or(MuffinError::Truncated)?;
        Ok(Self {
            payload: Payload::decode(encoded)?,
            encoded: encoded.to_vec(),
            signature: *signature,
        })
    }

    /// The complete credential as one line of base64url text.
    pub fn to_text(&self) -> String {
        URL_SAFE_NO_PAD.encode([self.encoded.as_slice(), &self.signature].concat())
    }

    pub fn payload(&self) -> &Payload {
        &self.payload
    }

    pub fn signature(&self) -> &[u8; SIGNATURE_LEN] {
        &self.signature
    }

    /// The bytes this muffin's signature must cover.
    pub fn signed_message(&self) -> Vec<u8> {
        signed_message(&self.encoded)
    }

    pub fn fingerprint(&self) -> Fingerprint {
        Fingerprint(Sha256::digest(&self.encoded).into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload() -> Payload {
        Payload {
            key_id: 1,
            baked_at_ms: 1_767_225_600_123,
            expires_at_ms: None,
            room: "qa-review".into(),
            seat: Some("security".into()),
            description: None,
        }
    }

    fn bake(payload: Payload) -> Muffin {
        Muffin::bake(payload, |_| [7; SIGNATURE_LEN]).unwrap()
    }

    /// Text of `payload_bytes` followed by a dummy signature.
    fn text_of(payload_bytes: &[u8]) -> String {
        URL_SAFE_NO_PAD.encode([payload_bytes, &[7; SIGNATURE_LEN]].concat())
    }

    #[test]
    fn layout_matches_the_documented_field_order() {
        let p = Payload {
            key_id: 9,
            baked_at_ms: 0x0102_0304_0506,
            expires_at_ms: Some(0x1112_1314_1516),
            room: "r".into(),
            seat: Some("s".into()),
            description: Some("d".into()),
        };
        assert_eq!(
            p.encode().unwrap(),
            [9, 1, 2, 3, 4, 5, 6, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 1, b'r', 1, b's', 1, b'd']
        );
    }

    #[test]
    fn seat_muffin_text_is_130_characters() {
        assert_eq!(bake(payload()).to_text().len(), 130);
    }

    #[test]
    fn signature_covers_the_context_and_the_payload() {
        let mut seen = Vec::new();
        let muffin = Muffin::bake(payload(), |message| {
            seen = message.to_vec();
            [0; SIGNATURE_LEN]
        })
        .unwrap();
        assert!(seen.starts_with(b"ToasterTalk muffin v1\0\x01"));
        assert_eq!(seen, muffin.signed_message());
    }

    #[test]
    fn text_round_trips_every_field() {
        let full = Payload {
            expires_at_ms: Some(MAX_TIME_MS),
            description: Some("é".repeat(127)),
            ..payload()
        };
        let room = Payload {
            seat: None,
            ..payload()
        };
        for p in [payload(), full, room] {
            let muffin = bake(p.clone());
            let parsed = Muffin::parse(&format!(" {}\r\n", muffin.to_text())).unwrap();
            assert_eq!(parsed, muffin);
            assert_eq!(parsed.payload(), &p);
        }
    }

    #[test]
    fn missing_or_surplus_bytes_are_refused() {
        let encoded = payload().encode().unwrap();
        for len in 0..encoded.len() {
            assert_eq!(
                Muffin::parse(&text_of(&encoded[..len])),
                Err(MuffinError::Truncated),
                "length {len}"
            );
        }
        let surplus = [encoded.as_slice(), &[0]].concat();
        assert_eq!(Muffin::parse(&text_of(&surplus)), Err(MuffinError::Surplus));
        assert_eq!(Muffin::parse(""), Err(MuffinError::Truncated));
    }

    #[test]
    fn text_that_is_not_canonical_base64url_is_refused() {
        let text = bake(payload()).to_text();
        for bad in [
            format!("{text}="),
            text.replacen(|_| true, "+", 1),
            format!("{} {}", &text[..10], &text[10..]),
        ] {
            assert_eq!(Muffin::parse(&bad), Err(MuffinError::Encoding), "{bad}");
        }
    }

    #[test]
    fn invalid_fields_are_refused_on_encoding() {
        let refused = |change: fn(&mut Payload)| {
            let mut p = payload();
            change(&mut p);
            p.encode().unwrap_err()
        };
        assert_eq!(refused(|p| p.room.clear()), MuffinError::RoomName);
        assert_eq!(refused(|p| p.room = "a b".into()), MuffinError::RoomName);
        assert_eq!(
            refused(|p| p.seat = Some("a/b".into())),
            MuffinError::SeatName
        );
        assert_eq!(refused(|p| p.baked_at_ms = 1 << 48), MuffinError::Time);
        assert_eq!(refused(|p| p.expires_at_ms = Some(0)), MuffinError::Time);
        assert_eq!(
            refused(|p| {
                p.seat = None;
                p.description = Some("role".into());
            }),
            MuffinError::DescriptionWithoutSeat
        );
    }

    #[test]
    fn invalid_fields_are_refused_on_parsing() {
        let head = [1, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        let parse = |tail: &[u8]| Muffin::parse(&text_of(&[&head, tail].concat())).unwrap_err();
        assert_eq!(parse(b"\x00\x01s\x00"), MuffinError::RoomName);
        assert_eq!(parse(b"\x01\xff\x01s\x00"), MuffinError::RoomName);
        assert_eq!(parse(b"\x01r\x01/\x00"), MuffinError::SeatName);
        assert_eq!(
            parse(b"\x01r\x00\x01d"),
            MuffinError::DescriptionWithoutSeat
        );
        for description in [b"\x01\xff", b"\x01\"", b"\x01\n"] {
            assert_eq!(
                parse(&[b"\x01r\x01s".as_slice(), description].concat()),
                MuffinError::Description(DescriptionError::Characters)
            );
        }
    }

    #[test]
    fn descriptions_are_limited_in_bytes() {
        assert_eq!(check_description(&"a".repeat(255)), Ok(()));
        assert_eq!(
            check_description(&"é".repeat(128)),
            Err(DescriptionError::TooLong(256))
        );
    }

    #[test]
    fn fingerprint_ignores_the_signature_and_tracks_the_payload() {
        let muffin = bake(payload());
        let resigned = Muffin::bake(payload(), |_| [8; SIGNATURE_LEN]).unwrap();
        assert_eq!(muffin.fingerprint(), resigned.fingerprint());
        let later = Payload {
            baked_at_ms: payload().baked_at_ms + 1,
            ..payload()
        };
        assert_ne!(muffin.fingerprint(), bake(later).fingerprint());
    }

    #[test]
    fn fingerprint_text_round_trips_and_rejects_other_text() {
        let fingerprint = bake(payload()).fingerprint();
        assert_eq!(fingerprint.to_string().parse(), Ok(fingerprint));
        for bad in ["", "ab", &"g".repeat(64), &"é".repeat(32)] {
            assert_eq!(bad.parse::<Fingerprint>(), Err(FingerprintError));
        }
    }

    #[test]
    fn debug_output_omits_the_signature() {
        let shown = format!("{:?}", bake(payload()));
        assert!(
            shown.contains("security") && !shown.contains("7, 7"),
            "{shown}"
        );
    }
}
