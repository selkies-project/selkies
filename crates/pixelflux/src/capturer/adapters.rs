/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Which adapter captures a monitor and which encodes it.
//!
//! The monitor's own adapter captures: the desktop is composed on it, so its pictures reach an
//! encoder there where they lie. On a machine with two adapters the one that encodes may be the
//! other. A caller that names it (`CaptureSettings::encode_node_index`, or a vendor in
//! `CaptureSettings::auto_gpu`) gets the capture on that one, the system carrying each picture
//! across; a caller that names none keeps the capture where the monitor is, and only where that
//! adapter does not encode the stream's codec does another's encoder read the pictures from memory. Neither is zero-copy, and [`Choice::carried`] says why.

/// What the choice reads of one adapter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Adapter {
    /// Its place in the system's own order, which `encode_node_index` counts by.
    pub index: i32,
    pub name: String,
    /// Its PCI vendor.
    pub vendor: u32,
    /// No GPU at all: the system's software renderer.
    pub software: bool,
}

/// The PCI vendor of the adapters NVENC runs on.
pub const NVIDIA: u32 = 0x10de;

/// Human vendor name -> PCI vendor IDs. The kernel has no such table (the
/// grouping is conventional), and pci.ids/hwdata is often absent in containers,
/// so this is the one mapping that must be embedded — kept to the names only.
pub(crate) const VENDOR_PCI_IDS: &[(&str, &[u32])] = &[
    ("nvidia", &[0x10de, 0x12d2]),
    ("amd", &[0x1002, 0x1022]),
    ("ati", &[0x1002]),
    ("intel", &[0x8086, 0x8087]),
    ("arm", &[0x13b5]),
    ("qualcomm", &[0x5143, 0x17cb]),
    ("broadcom", &[0x14e4]),
    ("apple", &[0x106b]),
    ("mediatek", &[0x14c3]),
    ("samsung", &[0x144d]),
    ("vmware", &[0x15ad]),
    ("microsoft", &[0x1414]),
    ("virtio", &[0x1af4]),
];

/// Parse an auto-GPU request (the CaptureSettings `auto_gpu` field, which selkies
/// fills from --auto-gpu / SELKIES_AUTO_GPU). `None` = disabled; `Some(None)` =
/// pick the first GPU overall ("true"); `Some(Some(token))` = pick the first GPU
/// whose kernel identity matches the case-insensitive token (vendor name, kernel
/// driver name, devicetree vendor prefix, or raw PCI vendor id).
pub(crate) fn parse_auto_gpu(value: &str) -> Option<Option<String>> {
    let value = value.to_lowercase();
    match value.as_str() {
        "" | "false" | "0" | "off" | "no" => None,
        "true" | "1" | "on" | "yes" => Some(None),
        token => Some(Some(token.to_string())),
    }
}

/// What the caller asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Wanted {
    /// Software encoding.
    Software,
    /// The adapter at this index.
    Index(i32),
    /// The first adapter of one of these vendors.
    Vendor(Vec<u32>),
    /// Whatever serves the monitor best.
    Any,
}

impl Wanted {
    /// What `encode_node_index` and `auto_gpu` ask for: an index of -1 the CPU, a lower one the
    /// vendor `auto_gpu` names by its name or its PCI ID, if any.
    pub fn of(encode_node_index: i32, auto_gpu: &str) -> Self {
        match encode_node_index {
            -1 => Wanted::Software,
            index if index >= 0 => Wanted::Index(index),
            _ => match parse_auto_gpu(auto_gpu) {
                Some(Some(token)) => Wanted::Vendor(
                    match VENDOR_PCI_IDS.iter().find(|(name, _)| *name == token) {
                        Some((_, ids)) => ids.to_vec(),
                        None => u32::from_str_radix(token.trim_start_matches("0x"), 16)
                            .into_iter()
                            .collect(),
                    },
                ),
                _ => Wanted::Any,
            },
        }
    }
}

/// Where a monitor is captured and encoded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Choice {
    /// The index of the adapter that captures; `None` where the system lists none.
    pub capture: Option<i32>,
    /// The index of the adapter that encodes, -1 for the CPU.
    pub encode: i32,
    /// Why the encoder cannot read a picture where the desktop was composed; `None` where it can.
    pub carried: Option<String>,
    /// What the caller asked for and cannot have.
    pub refused: Option<String>,
}

/// Choose for a monitor on adapter `own`, `None` where the system does not say, among adapters
/// that encode the stream's codec where `encodes` says so.
pub fn choose(
    adapters: &[Adapter],
    own: Option<i32>,
    wanted: Wanted,
    encodes: impl Fn(&Adapter) -> bool,
) -> Choice {
    let at = |index: i32| adapters.iter().find(|a| a.index == index);
    let encodes = |a: &&Adapter| !a.software && encodes(a);
    let own = own
        .and_then(at)
        .or_else(|| adapters.iter().find(|a| !a.software))
        .or(adapters.first());
    let capture = own.map(|a| a.index);
    let mut refused = None;
    let named = match wanted {
        Wanted::Software => {
            return Choice {
                capture,
                encode: -1,
                carried: Some("software encoding reads its pictures from memory".into()),
                refused,
            };
        }
        Wanted::Index(index) => {
            let named = at(index);
            if named.is_none() {
                refused = Some(format!("there is no adapter {index}"));
            }
            named
        }
        Wanted::Vendor(ids) => {
            let named = adapters
                .iter()
                .find(|a| ids.contains(&a.vendor) && !a.software);
            if named.is_none() {
                refused = Some("no adapter is of the vendor asked for".into());
            }
            named
        }
        Wanted::Any => None,
    };
    let Some(own) = own else {
        return Choice {
            capture,
            encode: -1,
            carried: Some("the system lists no adapter".into()),
            refused,
        };
    };
    match named.filter(encodes) {
        Some(named) if named.index == own.index => Choice {
            capture,
            encode: own.index,
            carried: None,
            refused,
        },
        Some(named) => Choice {
            capture: Some(named.index),
            encode: named.index,
            carried: Some(format!(
                "the monitor is {}'s and the system carries each picture to {}",
                own.name, named.name
            )),
            refused,
        },
        None => {
            // A named adapter nothing encodes on is still the caller's choice against another's.
            let encoder = match named {
                Some(named) => Some(named),
                None if encodes(&own) => Some(own),
                None => adapters.iter().find(encodes),
            };
            Choice {
                capture,
                encode: encoder.map_or(own.index, |a| a.index),
                carried: match encoder {
                    Some(a) if a.index == own.index && encodes(&a) => None,
                    Some(a) if encodes(&a) => Some(format!(
                        "the monitor is {}'s, which has no encoder, and {} encodes from memory",
                        own.name, a.name
                    )),
                    other => Some(format!("no encoder runs on {}", other.unwrap_or(own).name)),
                },
                refused,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INTEL: u32 = 0x8086;
    const AMD: u32 = 0x1002;

    fn adapters(vendors: &[(u32, bool)]) -> Vec<Adapter> {
        vendors
            .iter()
            .zip(0..)
            .map(|(&(vendor, software), index)| Adapter {
                index,
                name: format!("adapter {index}"),
                vendor,
                software,
            })
            .collect()
    }

    /// A codec only NVIDIA's adapters encode.
    fn nvidia(adapter: &Adapter) -> bool {
        adapter.vendor == NVIDIA
    }

    /// A monitor on an NVIDIA adapter is captured and encoded there, also where another NVIDIA
    /// one comes first.
    #[test]
    fn the_monitors_own_adapter_serves_it() {
        let two = adapters(&[(NVIDIA, false), (NVIDIA, false)]);
        for own in [0, 1] {
            let choice = choose(&two, Some(own), Wanted::Any, nvidia);
            assert_eq!((choice.capture, choice.encode), (Some(own), own));
            assert_eq!(choice.carried, None, "nothing lies between them");
        }
    }

    /// A hybrid laptop: the picture stays on the adapter it is composed on, the other encodes it
    /// from memory, and nothing calls that zero-copy.
    #[test]
    fn a_hybrid_machine_says_the_picture_is_carried() {
        let hybrid = adapters(&[(INTEL, false), (NVIDIA, false), (0x1414, true)]);
        let choice = choose(&hybrid, Some(0), Wanted::Any, nvidia);
        assert_eq!((choice.capture, choice.encode), (Some(0), 1));
        assert!(choice.carried.unwrap().contains("from memory"));
        for wanted in [Wanted::Index(1), Wanted::Vendor(vec![NVIDIA])] {
            let choice = choose(&hybrid, Some(0), wanted, nvidia);
            assert_eq!((choice.capture, choice.encode), (Some(1), 1));
            assert!(choice.carried.unwrap().contains("carries each picture"));
            assert_eq!(choice.refused, None);
        }
    }

    /// Where the monitor's own adapter encodes too, the picture stays there, and a codec it does
    /// not encode goes to the one that does.
    #[test]
    fn each_codec_goes_where_it_is_encoded() {
        let hybrid = adapters(&[(INTEL, false), (NVIDIA, false), (0x1414, true)]);
        let both = choose(&hybrid, Some(0), Wanted::Any, |_| true);
        assert_eq!((both.capture, both.encode), (Some(0), 0));
        assert_eq!(both.carried, None);
        let other = choose(&hybrid, Some(0), Wanted::Any, nvidia);
        assert_eq!((other.capture, other.encode), (Some(0), 1));
        assert!(other.carried.is_some());
        let named = choose(&hybrid, Some(1), Wanted::Vendor(vec![INTEL]), |_| true);
        assert_eq!((named.capture, named.encode), (Some(0), 0));
        let alone = adapters(&[(AMD, false)]);
        assert_eq!(choose(&alone, Some(0), Wanted::Any, |_| true).carried, None);
    }

    /// An adapter named by index wins over the monitor's own, and one that encodes nothing is not
    /// swapped for one that does.
    #[test]
    fn a_named_adapter_is_kept() {
        let mixed = adapters(&[(NVIDIA, false), (AMD, false), (NVIDIA, false)]);
        let named = choose(&mixed, Some(0), Wanted::Index(2), nvidia);
        assert_eq!((named.capture, named.encode), (Some(2), 2));
        let idle = choose(&mixed, Some(0), Wanted::Index(1), nvidia);
        assert_eq!((idle.capture, idle.encode), (Some(0), 1));
        assert!(
            idle.carried
                .unwrap()
                .contains("no encoder runs on adapter 1")
        );
        let absent = choose(&mixed, Some(0), Wanted::Index(7), nvidia);
        assert_eq!((absent.capture, absent.encode), (Some(0), 0));
        assert!(absent.refused.unwrap().contains("no adapter 7"));
    }

    /// The settings name an adapter by index, by vendor, by PCI ID, or not at all.
    #[test]
    fn the_settings_say_what_is_wanted() {
        assert_eq!(Wanted::of(-1, "nvidia"), Wanted::Software);
        assert_eq!(Wanted::of(2, "nvidia"), Wanted::Index(2));
        assert_eq!(Wanted::of(-2, "true"), Wanted::Any);
        assert_eq!(Wanted::of(-2, ""), Wanted::Any);
        assert_eq!(Wanted::of(-2, "AMD"), Wanted::Vendor(vec![AMD, 0x1022]));
        assert_eq!(Wanted::of(-2, "0x8086"), Wanted::Vendor(vec![INTEL]));
        assert_eq!(Wanted::of(-2, "nonsense"), Wanted::Vendor(Vec::new()));
    }

    /// Without an NVIDIA adapter, with software asked for, and with nothing listed at all, the CPU
    /// encodes what the monitor's adapter captured.
    #[test]
    fn the_cpu_encodes_where_no_adapter_does() {
        let amd = adapters(&[(AMD, false), (0x1414, true)]);
        let choice = choose(&amd, Some(0), Wanted::Any, nvidia);
        assert_eq!(choice.capture, Some(0));
        assert!(choice.carried.is_some());
        let asked = choose(
            &adapters(&[(NVIDIA, false)]),
            Some(0),
            Wanted::Software,
            nvidia,
        );
        assert_eq!((asked.capture, asked.encode), (Some(0), -1));
        assert!(asked.carried.is_some());
        let none = choose(&[], None, Wanted::Any, nvidia);
        assert_eq!((none.capture, none.encode), (None, -1));
        let unknown = choose(
            &adapters(&[(0x1414, true), (AMD, false)]),
            None,
            Wanted::Any,
            nvidia,
        );
        assert_eq!(
            unknown.capture,
            Some(1),
            "a GPU before the software renderer"
        );
    }
}
