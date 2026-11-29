//! Device ID scheme (ARCHITECTURE §5.2): 9 decimal digits, random (not
//! sequential), the last digit is a Luhn check digit. Payload space is 10^8;
//! payload `0` is reserved. Displayed as `123 456 789`.

use std::fmt;
use std::str::FromStr;

/// Exclusive upper bound of the 8-digit payload.
pub const PAYLOAD_SPACE: u32 = 100_000_000;

/// A validated 9-digit device ID (payload * 10 + Luhn check digit).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DeviceId(u32);

/// Why a textual or numeric ID was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceIdError {
    /// Not exactly 9 digits (spaces and '-' are ignored).
    BadLength,
    /// A character other than a digit, space or '-'.
    BadChar,
    /// The check digit does not match (typo).
    BadChecksum,
    /// Payload 0 is reserved.
    Reserved,
}

impl fmt::Display for DeviceIdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            DeviceIdError::BadLength => "an ID has exactly 9 digits",
            DeviceIdError::BadChar => "an ID may contain only digits",
            DeviceIdError::BadChecksum => "the ID contains a typo (check digit mismatch)",
            DeviceIdError::Reserved => "this ID is reserved",
        })
    }
}

impl std::error::Error for DeviceIdError {}

/// Luhn check digit for the given digits (most significant first).
pub fn luhn_check_digit(digits: &[u8]) -> u8 {
    let mut sum = 0u32;
    // The check digit will be appended, so the rightmost payload digit is doubled.
    for (i, &d) in digits.iter().rev().enumerate() {
        let mut d = u32::from(d);
        if i % 2 == 0 {
            d *= 2;
            if d > 9 {
                d -= 9;
            }
        }
        sum += d;
    }
    ((10 - (sum % 10)) % 10) as u8
}

fn payload_digits(payload: u32) -> [u8; 8] {
    let mut out = [0u8; 8];
    let mut p = payload;
    for slot in out.iter_mut().rev() {
        *slot = (p % 10) as u8;
        p /= 10;
    }
    out
}

impl DeviceId {
    /// Builds an ID from an 8-digit payload (`1..10^8`), appending the check digit.
    pub fn from_payload(payload: u32) -> Result<Self, DeviceIdError> {
        if payload == 0 {
            return Err(DeviceIdError::Reserved);
        }
        if payload >= PAYLOAD_SPACE {
            return Err(DeviceIdError::BadLength);
        }
        let check = luhn_check_digit(&payload_digits(payload));
        Ok(DeviceId(payload * 10 + u32::from(check)))
    }

    /// Maps a uniformly random `u32` onto a uniformly random ID using
    /// rejection sampling. Returns `None` when the sample must be redrawn.
    pub fn from_random_u32(sample: u32) -> Option<Self> {
        // Largest multiple of PAYLOAD_SPACE that fits in u32 (42 * 10^8).
        const LIMIT: u32 = (u32::MAX / PAYLOAD_SPACE) * PAYLOAD_SPACE;
        if sample >= LIMIT {
            return None;
        }
        DeviceId::from_payload(sample % PAYLOAD_SPACE).ok()
    }

    /// Validates a numeric 9-digit ID (as stored in the database / protobuf).
    pub fn from_u32(value: u32) -> Result<Self, DeviceIdError> {
        if value >= PAYLOAD_SPACE * 10 {
            return Err(DeviceIdError::BadLength);
        }
        let id = DeviceId::from_payload(value / 10)?;
        if id.0 != value {
            return Err(DeviceIdError::BadChecksum);
        }
        Ok(id)
    }

    /// The numeric value (payload * 10 + check digit).
    pub const fn get(self) -> u32 {
        self.0
    }
}

impl FromStr for DeviceId {
    type Err = DeviceIdError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut value = 0u32;
        let mut n = 0;
        for c in s.trim().chars() {
            match c {
                '0'..='9' => {
                    n += 1;
                    if n > 9 {
                        return Err(DeviceIdError::BadLength);
                    }
                    value = value * 10 + (c as u32 - '0' as u32);
                }
                ' ' | '-' | '\u{a0}' => {}
                _ => return Err(DeviceIdError::BadChar),
            }
        }
        if n != 9 {
            return Err(DeviceIdError::BadLength);
        }
        DeviceId::from_u32(value)
    }
}

impl fmt::Display for DeviceId {
    /// `123 456 789` (always 9 digits, zero-padded).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let v = self.0;
        write!(
            f,
            "{:03} {:03} {:03}",
            v / 1_000_000,
            (v / 1000) % 1000,
            v % 1000
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn luhn_known_vector() {
        // Classic Luhn example: 7992739871 -> check digit 3.
        assert_eq!(luhn_check_digit(&[7, 9, 9, 2, 7, 3, 9, 8, 7, 1]), 3);
    }

    #[test]
    fn roundtrip_display_parse() {
        let id = DeviceId::from_payload(12_345_678).unwrap();
        let text = id.to_string();
        assert_eq!(text.len(), 11);
        assert_eq!(text.parse::<DeviceId>().unwrap(), id);
        assert_eq!(text.replace(' ', "").parse::<DeviceId>().unwrap(), id);
        assert_eq!(DeviceId::from_u32(id.get()).unwrap(), id);
    }

    #[test]
    fn leading_zeros_are_padded() {
        let id = DeviceId::from_payload(42).unwrap();
        assert!(id.to_string().starts_with("000 000 4"));
        assert_eq!(id.to_string().parse::<DeviceId>().unwrap(), id);
    }

    #[test]
    fn every_single_digit_typo_is_detected() {
        let id = DeviceId::from_payload(31_415_926).unwrap();
        let digits: Vec<u8> = format!("{:09}", id.get()).bytes().collect();
        for pos in 0..9 {
            for d in b'0'..=b'9' {
                if d == digits[pos] {
                    continue;
                }
                let mut t = digits.clone();
                t[pos] = d;
                let s = String::from_utf8(t).unwrap();
                assert!(s.parse::<DeviceId>().is_err(), "typo {s} not detected");
            }
        }
    }

    #[test]
    fn adjacent_transpositions_mostly_detected() {
        // Luhn detects all adjacent transpositions except 09<->90.
        let id = DeviceId::from_payload(12_345_678).unwrap();
        let digits: Vec<u8> = format!("{:09}", id.get()).bytes().collect();
        for pos in 0..8 {
            if digits[pos] == digits[pos + 1] {
                continue;
            }
            let mut t = digits.clone();
            t.swap(pos, pos + 1);
            let s = String::from_utf8(t).unwrap();
            assert!(
                s.parse::<DeviceId>().is_err(),
                "transposition {s} not detected"
            );
        }
    }

    #[test]
    fn rejects_malformed() {
        assert_eq!(
            "12345678".parse::<DeviceId>(),
            Err(DeviceIdError::BadLength)
        );
        assert_eq!(
            "1234567890".parse::<DeviceId>(),
            Err(DeviceIdError::BadLength)
        );
        assert_eq!("12345678a".parse::<DeviceId>(), Err(DeviceIdError::BadChar));
        assert_eq!(
            "000 000 000".parse::<DeviceId>(),
            Err(DeviceIdError::Reserved)
        );
        assert_eq!(
            DeviceId::from_payload(PAYLOAD_SPACE),
            Err(DeviceIdError::BadLength)
        );
        assert_eq!(
            DeviceId::from_u32(1_000_000_000),
            Err(DeviceIdError::BadLength)
        );
    }

    #[test]
    fn random_mapping_rejects_tail() {
        assert!(DeviceId::from_random_u32(u32::MAX).is_none());
        assert!(DeviceId::from_random_u32(0).is_none()); // payload 0 reserved
        let id = DeviceId::from_random_u32(4_199_999_999).unwrap();
        assert_eq!(id.get() / 10, 99_999_999);
    }
}
