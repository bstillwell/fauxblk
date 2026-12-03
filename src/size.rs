//! Capacity parsing and the IDEMA LBA count formula drive vendors use.

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// A capacity in bytes. Parses things like `18TB`, `1.92T`, `512GiB` or a raw
/// byte count. Bare suffixes (`T`, `G`) are decimal, the same way drive
/// vendors label their products.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Capacity(pub u64);

impl Capacity {
    pub fn bytes(self) -> u64 {
        self.0
    }

    /// Capacity in whole decimal gigabytes, as used by the IDEMA formula.
    pub fn decimal_gb(self) -> u64 {
        self.0 / 1_000_000_000
    }
}

#[derive(Debug, thiserror::Error)]
#[error("invalid capacity '{0}'")]
pub struct ParseCapacityError(String);

impl std::str::FromStr for Capacity {
    type Err = ParseCapacityError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let err = || ParseCapacityError(s.to_string());
        let t = s.trim();
        let split = t
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(t.len());
        let (num, suffix) = t.split_at(split);
        let num: f64 = num.parse().map_err(|_| err())?;
        let mult: f64 = match suffix.trim().to_ascii_lowercase().as_str() {
            "" | "b" => 1.0,
            "k" | "kb" => 1e3,
            "m" | "mb" => 1e6,
            "g" | "gb" => 1e9,
            "t" | "tb" => 1e12,
            "p" | "pb" => 1e15,
            "kib" => 1024.0,
            "mib" => 1024.0 * 1024.0,
            "gib" => 1024.0 * 1024.0 * 1024.0,
            "tib" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
            _ => return Err(err()),
        };
        let bytes = num * mult;
        if !bytes.is_finite() || bytes < 0.0 || bytes > u64::MAX as f64 {
            return Err(err());
        }
        Ok(Capacity(bytes.round() as u64))
    }
}

impl fmt::Display for Capacity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let b = self.0 as f64;
        let units = [
            (1e15, "PB"),
            (1e12, "TB"),
            (1e9, "GB"),
            (1e6, "MB"),
            (1e3, "KB"),
        ];
        for (scale, name) in units {
            if b >= scale {
                let v = b / scale;
                return if (v - v.round()).abs() < 0.005 {
                    write!(f, "{}{}", v.round(), name)
                } else {
                    write!(f, "{:.2}{}", v, name)
                };
            }
        }
        write!(f, "{}B", self.0)
    }
}

impl Capacity {
    /// Lossless string form: the largest unit that divides evenly, e.g.
    /// `8TB`, `256MiB`, or a plain byte count.
    pub fn exact_string(self) -> String {
        const UNITS: &[(u64, &str)] = &[
            (1 << 50, "PiB"),
            (1_000_000_000_000_000, "PB"),
            (1 << 40, "TiB"),
            (1_000_000_000_000, "TB"),
            (1 << 30, "GiB"),
            (1_000_000_000, "GB"),
            (1 << 20, "MiB"),
            (1_000_000, "MB"),
            (1 << 10, "KiB"),
            (1_000, "KB"),
        ];
        for &(scale, name) in UNITS {
            if self.0 >= scale && self.0.is_multiple_of(scale) {
                return format!("{}{}", self.0 / scale, name);
            }
        }
        self.0.to_string()
    }
}

impl Serialize for Capacity {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.exact_string())
    }
}

impl<'de> Deserialize<'de> for Capacity {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Num(u64),
            Str(String),
        }
        match Raw::deserialize(d)? {
            Raw::Num(n) => Ok(Capacity(n)),
            Raw::Str(s) => s.parse().map_err(serde::de::Error::custom),
        }
    }
}

/// Number of logical blocks for an advertised capacity, per IDEMA LBA1-03.
///
/// This is why an "8TB" drive reports 15,628,053,168 sectors rather than a
/// round number. Some very large drives deviate from it; profiles can pin an
/// exact sector count for those. Capacities under 50GB fall back to a plain division.
pub fn idema_lba_count(cap: Capacity, logical_block_size: u32) -> u64 {
    let gb = cap.decimal_gb();
    if gb < 50 {
        return cap.bytes() / logical_block_size as u64;
    }
    match logical_block_size {
        512 => 97_696_368 + 1_953_504 * (gb - 50),
        4096 => 12_212_046 + 244_188 * (gb - 50),
        n => cap.bytes() / n as u64,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_suffixes() {
        assert_eq!("18TB".parse::<Capacity>().unwrap().0, 18_000_000_000_000);
        assert_eq!("1.92T".parse::<Capacity>().unwrap().0, 1_920_000_000_000);
        assert_eq!("512GiB".parse::<Capacity>().unwrap().0, 512 << 30);
        assert_eq!("4096".parse::<Capacity>().unwrap().0, 4096);
        assert!("12XB".parse::<Capacity>().is_err());
        assert!("".parse::<Capacity>().is_err());
    }

    #[test]
    fn display_round_trips() {
        for s in ["18TB", "1.92TB", "500GB"] {
            let c: Capacity = s.parse().unwrap();
            assert_eq!(c.to_string(), s);
        }
    }

    #[test]
    fn exact_string_is_lossless() {
        for (bytes, want) in [
            (8_000_000_000_000, "8TB"),
            (1_920_000_000_000, "1920GB"),
            (256 << 20, "256MiB"),
            (4096, "4KiB"),
            (12345, "12345"),
        ] {
            let c = Capacity(bytes);
            assert_eq!(c.exact_string(), want);
            assert_eq!(want.parse::<Capacity>().unwrap(), c);
        }
    }

    #[test]
    fn idema_matches_real_drives() {
        // Any 8TB 512e drive
        assert_eq!(idema_lba_count("8TB".parse().unwrap(), 512), 15_628_053_168);
        // Samsung 990 PRO 2TB
        assert_eq!(idema_lba_count("2TB".parse().unwrap(), 512), 3_907_029_168);
        // 4Kn 8TB drive
        assert_eq!(idema_lba_count("8TB".parse().unwrap(), 4096), 1_953_506_646);
    }
}
