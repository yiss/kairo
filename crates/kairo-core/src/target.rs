use serde::{Deserialize, Serialize};

/// Console generation and protocol revision.
///
/// Numeric values match the wire/version table used by the Remote Play
/// ecosystem (and chiaki) so they can be persisted and compared directly.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
#[repr(u32)]
pub enum Target {
    Ps4Unknown = 0,
    Ps4_8 = 800,
    Ps4_9 = 900,
    #[default]
    Ps4_10 = 1000,
    Ps5Unknown = 1_000_000,
    Ps5_1 = 1_000_100,
}

impl Target {
    pub const fn from_u32(v: u32) -> Option<Target> {
        match v {
            0 => Some(Target::Ps4Unknown),
            800 => Some(Target::Ps4_8),
            900 => Some(Target::Ps4_9),
            1000 => Some(Target::Ps4_10),
            1_000_000 => Some(Target::Ps5Unknown),
            1_000_100 => Some(Target::Ps5_1),
            _ => None,
        }
    }

    pub const fn is_ps5(self) -> bool {
        (self as u32) >= (Target::Ps5Unknown as u32)
    }

    pub const fn is_unknown(self) -> bool {
        matches!(self, Target::Ps4Unknown | Target::Ps5Unknown)
    }

    /// Value of the `RP-Version` header for this target, if known.
    pub const fn rp_version(self) -> Option<&'static str> {
        match self {
            Target::Ps4_8 => Some("8.0"),
            Target::Ps4_9 => Some("9.0"),
            Target::Ps4_10 => Some("10.0"),
            Target::Ps5_1 => Some("1.0"),
            _ => None,
        }
    }

    /// Parse the `RP-Version` reported by a console.
    pub fn from_rp_version(version: &str, is_ps5: bool) -> Target {
        if is_ps5 {
            return if version == "1.0" {
                Target::Ps5_1
            } else {
                Target::Ps5Unknown
            };
        }
        match version {
            "8.0" => Target::Ps4_8,
            "9.0" => Target::Ps4_9,
            "10.0" => Target::Ps4_10,
            _ => Target::Ps4Unknown,
        }
    }

    /// Translate the `system-version` reported by discovery into a target.
    pub fn from_system_version(system_version: &str, is_ps5: bool) -> Target {
        // The console sends a plain integer such as "8050001"; mirror C's
        // atoi() by consuming the leading digits.
        let digits: String = system_version
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        let version: u32 = digits.parse().unwrap_or(0);
        if version >= 8_050_001 && is_ps5 {
            Target::Ps5_1
        } else if version >= 8_050_000 && is_ps5 {
            Target::Ps5Unknown
        } else if version >= 8_000_000 {
            Target::Ps4_10
        } else if version >= 7_000_000 {
            Target::Ps4_9
        } else if version > 0 {
            Target::Ps4_8
        } else {
            Target::Ps4Unknown
        }
    }

    /// Takion protocol revision used on the UDP stream (PS4: 9, PS5: 12).
    pub const fn takion_version(self) -> u8 {
        if self.is_ps5() { 12 } else { 9 }
    }

    /// Default target used when a user just says "PS4" or "PS5".
    pub const fn default_for(is_ps5: bool) -> Target {
        if is_ps5 {
            Target::Ps5_1
        } else {
            Target::Ps4_10
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rp_version_roundtrip() {
        for t in [Target::Ps4_8, Target::Ps4_9, Target::Ps4_10, Target::Ps5_1] {
            let v = t.rp_version().unwrap();
            assert_eq!(Target::from_rp_version(v, t.is_ps5()), t);
        }
    }

    #[test]
    fn discovery_version_translation() {
        assert_eq!(Target::from_system_version("8050001", true), Target::Ps5_1);
        assert_eq!(
            Target::from_system_version("8050000", true),
            Target::Ps5Unknown
        );
        assert_eq!(
            Target::from_system_version("8000000", false),
            Target::Ps4_10
        );
        assert_eq!(Target::from_system_version("7500000", false), Target::Ps4_9);
        assert_eq!(Target::from_system_version("6000000", false), Target::Ps4_8);
        assert_eq!(Target::from_system_version("", false), Target::Ps4Unknown);
    }
}
