//! Meshtastic region and modem-preset codes, shared by the Meshtastic
//! transport, the web admin and the setup wizard so they agree on one list.
//!
//! The values, names and labels are taken from upstream
//! `meshtastic/protobufs` `config.proto` (`Config.LoRaConfig.RegionCode` and
//! `ModemPreset`). `UNSET` (region 0) is deliberately left out: writing it to
//! a radio stops it transmitting, so nothing in Supply Drop ever names it as a
//! choice.

/// One Meshtastic enum value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MeshtasticCode {
    /// Upstream enum name, e.g. `"EU_868"` or `"LONG_FAST"`.
    pub name: &'static str,
    /// Upstream enum value.
    pub value: i32,
    /// Upstream human-readable label.
    pub label: &'static str,
    /// Deprecated upstream; still accepted, but warned about.
    pub deprecated: bool,
}

/// Meshtastic region codes 1 and up (`RegionCode`, without `UNSET`).
pub const REGIONS: &[MeshtasticCode] = &[
    MeshtasticCode {
        name: "US",
        value: 1,
        label: "United States",
        deprecated: false,
    },
    MeshtasticCode {
        name: "EU_433",
        value: 2,
        label: "European Union 433MHz",
        deprecated: false,
    },
    MeshtasticCode {
        name: "EU_868",
        value: 3,
        label: "European Union 868MHz",
        deprecated: false,
    },
    MeshtasticCode {
        name: "CN",
        value: 4,
        label: "China",
        deprecated: false,
    },
    MeshtasticCode {
        name: "JP",
        value: 5,
        label: "Japan",
        deprecated: false,
    },
    MeshtasticCode {
        name: "ANZ",
        value: 6,
        label: "Australia / Brazil / New Zealand",
        deprecated: false,
    },
    MeshtasticCode {
        name: "KR",
        value: 7,
        label: "Korea",
        deprecated: false,
    },
    MeshtasticCode {
        name: "TW",
        value: 8,
        label: "Taiwan",
        deprecated: false,
    },
    MeshtasticCode {
        name: "RU",
        value: 9,
        label: "Russia",
        deprecated: false,
    },
    MeshtasticCode {
        name: "IN",
        value: 10,
        label: "India",
        deprecated: false,
    },
    MeshtasticCode {
        name: "NZ_865",
        value: 11,
        label: "New Zealand 865MHz",
        deprecated: false,
    },
    MeshtasticCode {
        name: "TH",
        value: 12,
        label: "Thailand",
        deprecated: false,
    },
    MeshtasticCode {
        name: "LORA_24",
        value: 13,
        label: "2.4 GHz",
        deprecated: false,
    },
    MeshtasticCode {
        name: "UA_433",
        value: 14,
        label: "Ukraine 433MHz",
        deprecated: false,
    },
    MeshtasticCode {
        name: "UA_868",
        value: 15,
        label: "Ukraine 868MHz",
        deprecated: true,
    },
    MeshtasticCode {
        name: "MY_433",
        value: 16,
        label: "Malaysia 433MHz",
        deprecated: false,
    },
    MeshtasticCode {
        name: "MY_919",
        value: 17,
        label: "Malaysia 919MHz",
        deprecated: false,
    },
    MeshtasticCode {
        name: "SG_923",
        value: 18,
        label: "Singapore 923MHz",
        deprecated: false,
    },
    MeshtasticCode {
        name: "PH_433",
        value: 19,
        label: "Philippines 433MHz",
        deprecated: false,
    },
    MeshtasticCode {
        name: "PH_868",
        value: 20,
        label: "Philippines 868MHz",
        deprecated: false,
    },
    MeshtasticCode {
        name: "PH_915",
        value: 21,
        label: "Philippines 915MHz",
        deprecated: false,
    },
    MeshtasticCode {
        name: "ANZ_433",
        value: 22,
        label: "Australia / New Zealand 433MHz",
        deprecated: false,
    },
    MeshtasticCode {
        name: "KZ_433",
        value: 23,
        label: "Kazakhstan 433MHz",
        deprecated: false,
    },
    MeshtasticCode {
        name: "KZ_863",
        value: 24,
        label: "Kazakhstan 863MHz",
        deprecated: false,
    },
    MeshtasticCode {
        name: "NP_865",
        value: 25,
        label: "Nepal 865MHz",
        deprecated: false,
    },
    MeshtasticCode {
        name: "BR_902",
        value: 26,
        label: "Brazil 902MHz",
        deprecated: false,
    },
    MeshtasticCode {
        name: "ITU1_2M",
        value: 27,
        label: "ITU Region 1 / Amateur 2m",
        deprecated: false,
    },
    MeshtasticCode {
        name: "ITU2_2M",
        value: 28,
        label: "ITU Region 2 / Amateur 2m",
        deprecated: false,
    },
    MeshtasticCode {
        name: "EU_866",
        value: 29,
        label: "European Union 866MHz",
        deprecated: false,
    },
    MeshtasticCode {
        name: "EU_874",
        value: 30,
        label: "European Union 874MHz",
        deprecated: false,
    },
    MeshtasticCode {
        name: "EU_917",
        value: 31,
        label: "European Union 917MHz",
        deprecated: false,
    },
    MeshtasticCode {
        name: "EU_N_868",
        value: 32,
        label: "European Union 868MHz (Narrow)",
        deprecated: false,
    },
    MeshtasticCode {
        name: "ITU3_2M",
        value: 33,
        label: "ITU Region 3 / Amateur 2m",
        deprecated: false,
    },
    MeshtasticCode {
        name: "ITU1_70CM",
        value: 34,
        label: "ITU Region 1 / Amateur 70cm",
        deprecated: false,
    },
    MeshtasticCode {
        name: "ITU2_70CM",
        value: 35,
        label: "ITU Region 2 / Amateur 70cm",
        deprecated: false,
    },
    MeshtasticCode {
        name: "ITU3_70CM",
        value: 36,
        label: "ITU Region 3 / Amateur 70cm",
        deprecated: false,
    },
    MeshtasticCode {
        name: "ITU2_125CM",
        value: 37,
        label: "ITU Region 2 / Amateur 1.25m",
        deprecated: false,
    },
];

/// Meshtastic modem presets (`ModemPreset`).
pub const MODEM_PRESETS: &[MeshtasticCode] = &[
    MeshtasticCode {
        name: "LONG_FAST",
        value: 0,
        label: "Long Range - Fast",
        deprecated: false,
    },
    MeshtasticCode {
        name: "LONG_SLOW",
        value: 1,
        label: "Long Range - Slow",
        deprecated: true,
    },
    MeshtasticCode {
        name: "VERY_LONG_SLOW",
        value: 2,
        label: "Very Long Range - Slow",
        deprecated: true,
    },
    MeshtasticCode {
        name: "MEDIUM_SLOW",
        value: 3,
        label: "Medium Range - Slow",
        deprecated: false,
    },
    MeshtasticCode {
        name: "MEDIUM_FAST",
        value: 4,
        label: "Medium Range - Fast",
        deprecated: false,
    },
    MeshtasticCode {
        name: "SHORT_SLOW",
        value: 5,
        label: "Short Range - Slow",
        deprecated: false,
    },
    MeshtasticCode {
        name: "SHORT_FAST",
        value: 6,
        label: "Short Range - Fast",
        deprecated: false,
    },
    MeshtasticCode {
        name: "LONG_MODERATE",
        value: 7,
        label: "Long Range - Moderate",
        deprecated: false,
    },
    MeshtasticCode {
        name: "SHORT_TURBO",
        value: 8,
        label: "Short Range - Turbo",
        deprecated: false,
    },
    MeshtasticCode {
        name: "LONG_TURBO",
        value: 9,
        label: "Long Range - Turbo",
        deprecated: false,
    },
    MeshtasticCode {
        name: "LITE_FAST",
        value: 10,
        label: "Lite - Fast",
        deprecated: false,
    },
    MeshtasticCode {
        name: "LITE_SLOW",
        value: 11,
        label: "Lite - Slow",
        deprecated: false,
    },
    MeshtasticCode {
        name: "NARROW_FAST",
        value: 12,
        label: "Narrow - Fast",
        deprecated: false,
    },
    MeshtasticCode {
        name: "NARROW_SLOW",
        value: 13,
        label: "Narrow - Slow",
        deprecated: false,
    },
    MeshtasticCode {
        name: "TINY_FAST",
        value: 14,
        label: "Tiny - Fast",
        deprecated: false,
    },
    MeshtasticCode {
        name: "TINY_SLOW",
        value: 15,
        label: "Tiny - Slow",
        deprecated: false,
    },
    MeshtasticCode {
        name: "MEDIUM_TURBO",
        value: 16,
        label: "Medium Range - Turbo",
        deprecated: false,
    },
];

/// The region with this upstream name. `None` for `"UNSET"` and for names
/// this version doesn't know. Names are upper case, as upstream spells them.
pub fn region_by_name(name: &str) -> Option<&'static MeshtasticCode> {
    REGIONS.iter().find(|c| c.name == name)
}

/// The region with this upstream value. `None` for 0 (`UNSET`) and for codes
/// this version doesn't know.
pub fn region_by_value(value: i32) -> Option<&'static MeshtasticCode> {
    REGIONS.iter().find(|c| c.value == value)
}

/// The modem preset with this upstream name, or `None` for an unknown name.
pub fn preset_by_name(name: &str) -> Option<&'static MeshtasticCode> {
    MODEM_PRESETS.iter().find(|c| c.name == name)
}

/// The modem preset with this upstream value, or `None` for an unknown one.
pub fn preset_by_value(value: i32) -> Option<&'static MeshtasticCode> {
    MODEM_PRESETS.iter().find(|c| c.value == value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_are_unique_and_round_trip() {
        for table in [REGIONS, MODEM_PRESETS] {
            for (i, a) in table.iter().enumerate() {
                for b in &table[i + 1..] {
                    assert_ne!(a.name, b.name);
                    assert_ne!(a.value, b.value);
                }
            }
        }
        for c in REGIONS {
            assert_eq!(region_by_name(c.name), Some(c));
            assert_eq!(region_by_value(c.value), Some(c));
        }
        for c in MODEM_PRESETS {
            assert_eq!(preset_by_name(c.name), Some(c));
            assert_eq!(preset_by_value(c.value), Some(c));
        }
    }

    #[test]
    fn unset_and_unknown_are_not_codes() {
        assert_eq!(region_by_name("UNSET"), None);
        assert_eq!(region_by_value(0), None);
        assert_eq!(region_by_name("us"), None, "names are upper case");
        assert_eq!(preset_by_name("MAX_RANGE"), None);
        assert_eq!(preset_by_value(99), None);
    }

    #[test]
    fn upstream_values_spot_check() {
        assert_eq!(region_by_name("US").map(|c| c.value), Some(1));
        assert_eq!(region_by_name("EU_868").map(|c| c.value), Some(3));
        assert_eq!(region_by_name("BR_902").map(|c| c.value), Some(26));
        assert_eq!(region_by_name("ITU2_125CM").map(|c| c.value), Some(37));
        assert_eq!(REGIONS.len(), 37);
        assert_eq!(preset_by_name("MEDIUM_SLOW").map(|c| c.value), Some(3));
        assert_eq!(preset_by_name("MEDIUM_TURBO").map(|c| c.value), Some(16));
        assert_eq!(MODEM_PRESETS.len(), 17);
        assert!(region_by_name("UA_868").unwrap().deprecated);
        assert!(preset_by_name("LONG_SLOW").unwrap().deprecated);
        assert!(preset_by_name("VERY_LONG_SLOW").unwrap().deprecated);
    }
}
