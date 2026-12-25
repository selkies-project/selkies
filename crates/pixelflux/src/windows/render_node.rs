/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Which adapter encodes, and the hardware encoders on it. The machine's adapters stand where the
//! render nodes do on Linux, counted in the order the system lists them.

use crate::capturer::adapters::{NVIDIA, VENDOR_PCI_IDS, Wanted, choose};
use crate::encoders::{self, Codec};
use crate::windows::{adapters, monitors};

/// The vendor of adapter `index` in lower case, or empty where there is none.
pub(crate) fn get_gpu_driver(index: i32) -> String {
    let Some(adapter) = adapters::at(index) else {
        return String::new();
    };
    VENDOR_PCI_IDS
        .iter()
        .find(|(_, ids)| ids.contains(&adapter.adapter.vendor))
        .map_or_else(
            || format!("{:#06x}", adapter.adapter.vendor),
            |(name, _)| (*name).to_string(),
        )
}

/// Whether an adapter's vendor has NVENC.
pub(crate) fn driver_selects_nvenc(vendor: &str) -> bool {
    vendor == "nvidia"
}

/// What a log line calls encode node `index`.
pub(crate) fn place(index: i32) -> String {
    format!("adapter {index}")
}

/// The PCI bus ID CUDA finds adapter `index` by.
pub(crate) fn pci_bus_id(index: i32) -> Option<String> {
    adapters::at(index)
        .filter(|a| a.adapter.vendor == NVIDIA)?
        .pci_bus_id()
}

/// The name of adapter `index`, or its number where there is none.
pub fn render_node_name(index: i32) -> String {
    adapters::at(index).map_or_else(|| place(index), |a| a.adapter.name)
}

/// No adapter has a device file: its name (`render_node_name`).
pub fn render_node_path(index: i32) -> String {
    render_node_name(index)
}

/// The hardware encoders a capture of the primary monitor gets for `encode_node_index` (`-1` for
/// none, below `-1` for the `auto_gpu` pick or whatever serves that monitor), by codec: the
/// backend's name and the formats it codes the codec in.
pub fn hardware_encoders(encode_node_index: i32, auto_gpu: &str) -> encoders::HardwareEncoders {
    let listed = adapters::list();
    let own = monitors::at(0).and_then(|monitor| adapters::own(&listed, &monitor));
    let neutral: Vec<_> = listed.into_iter().map(|a| a.adapter).collect();
    // Each codec for itself: on a machine with two adapters another may have the encoder of it.
    [Codec::H264, Codec::H265, Codec::Av1, Codec::Vp8, Codec::Vp9]
        .into_iter()
        .filter_map(|codec| {
            let wanted = Wanted::of(encode_node_index, auto_gpu);
            let choice = choose(&neutral, own, wanted, |a| adapters::encodes(a.index, codec));
            if choice.encode < 0 {
                return None;
            }
            encoders::hardware_encoders(choice.encode)
                .into_iter()
                .find(|(served, ..)| *served == codec)
        })
        .collect()
}
