/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The machine's display adapters, and the Direct3D 11 device a capture runs on.

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::{Mutex, OnceLock};

use windows::Wdk::Graphics::Direct3D::{
    D3DKMT_ADAPTERADDRESS, D3DKMT_CLOSEADAPTER, D3DKMT_OPENADAPTERFROMLUID,
    D3DKMT_QUERYADAPTERINFO, D3DKMTCloseAdapter, D3DKMTOpenAdapterFromLuid, D3DKMTQueryAdapterInfo,
    KMTQAITYPE_ADAPTERADDRESS,
};
use windows::Win32::Foundation::{HMODULE, LUID};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_DRIVER_TYPE_WARP,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_FLAG, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIAdapter, IDXGIAdapter1, IDXGIDevice,
    IDXGIFactory1, IDXGIOutput,
};
use windows::core::Interface;

use super::monitors::{self, Monitor};
use super::text;
use crate::CaptureSettings;
use crate::capturer::adapters::{Adapter, NVIDIA};
use crate::encoders::mediafoundation::{self, MediaFoundationEncoder};
use crate::encoders::nvenc::SESSIONS_TAKEN;
use crate::encoders::nvenc::d3d11::{self, TextureEncoder};
use crate::encoders::{Codec, Formats, FrameSource, MEDIA_FOUNDATION, ProbeAnswer};

/// One adapter as the system lists it.
#[derive(Clone)]
pub(crate) struct Listed {
    pub adapter: Adapter,
    pub luid: LUID,
    pub handle: IDXGIAdapter1,
}

/// A fresh view of the adapters and their outputs, which one made earlier does not follow.
pub(super) fn factory() -> Result<IDXGIFactory1, String> {
    // SAFETY: the call only makes an object.
    unsafe { CreateDXGIFactory1() }.map_err(|e| format!("CreateDXGIFactory1: {e}"))
}

/// What the system says of the adapter `handle` at `index`.
fn listed(handle: IDXGIAdapter1, index: i32) -> Option<Listed> {
    // SAFETY: the call fills the description it returns.
    let desc = unsafe { handle.GetDesc1() }.ok()?;
    Some(Listed {
        adapter: Adapter {
            index,
            name: text(&desc.Description),
            vendor: desc.VendorId,
            software: desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0,
        },
        luid: desc.AdapterLuid,
        handle,
    })
}

/// Every adapter, in the order `CaptureSettings::encode_node_index` counts by.
pub(crate) fn list() -> Vec<Listed> {
    let Ok(factory) = factory() else {
        return Vec::new();
    };
    // SAFETY: an index past the last adapter is an error, which ends the walk.
    (0..)
        .map_while(|i| Some((unsafe { factory.EnumAdapters1(i) }.ok()?, i as i32)))
        .filter_map(|(handle, index)| listed(handle, index))
        .collect()
}

/// Whether the machine has a GPU: an adapter that is not the system's software renderer, as which a
/// virtual machine's plain display is listed too.
pub fn gpu_present() -> bool {
    list().iter().any(|listed| !listed.adapter.software)
}

/// The adapter at `index`.
pub(crate) fn at(index: i32) -> Option<Listed> {
    list().into_iter().find(|a| a.adapter.index == index)
}

/// The output that shows `monitor`, on whichever adapter the system lists it.
pub(super) fn output(listed: &[Listed], monitor: &Monitor) -> Option<IDXGIOutput> {
    listed.iter().find_map(|a| {
        // SAFETY: an index past the last output is an error, which ends the walk.
        (0..)
            .map_while(|i| unsafe { a.handle.EnumOutputs(i) }.ok())
            .find(|output| {
                // SAFETY: the call fills the description it returns.
                unsafe { output.GetDesc() }.is_ok_and(|desc| desc.Monitor == monitor.handle)
            })
    })
}

/// The adapter `monitor` hangs on. The display configuration names it; the system moves an output
/// of a hybrid machine to the adapter a process prefers, so its listing under one says less, and
/// is asked only for an indirect display, whose own adapter renders nothing and is not listed.
pub(crate) fn own(listed: &[Listed], monitor: &Monitor) -> Option<i32> {
    let named = monitors::path(&monitor.device).and_then(|path| {
        listed
            .iter()
            .find(|a| a.luid == path.adapter)
            .map(|a| a.adapter.index)
    });
    named.or_else(|| {
        let output = output(listed, monitor)?;
        // SAFETY: the output's parent is the adapter it was listed under.
        index_of(listed, unsafe { output.GetParent() }.ok()?)
    })
}

/// The index of the adapter `handle` is.
pub(super) fn index_of(listed: &[Listed], handle: IDXGIAdapter1) -> Option<i32> {
    let luid = self::listed(handle, 0)?.luid;
    listed
        .iter()
        .find(|a| a.luid == luid)
        .map(|a| a.adapter.index)
}

impl Listed {
    /// Its address on the PCI bus as `domain:bus:device.function`, which the kernel driver tells
    /// without a domain.
    pub fn pci_bus_id(&self) -> Option<String> {
        let mut open = D3DKMT_OPENADAPTERFROMLUID {
            AdapterLuid: self.luid,
            ..Default::default()
        };
        // SAFETY: the calls read and write the structures they are handed, whose sizes they are
        // told, and the adapter opened here is closed here.
        unsafe {
            if D3DKMTOpenAdapterFromLuid(&mut open).is_err() {
                return None;
            }
            let mut address = D3DKMT_ADAPTERADDRESS::default();
            let mut query = D3DKMT_QUERYADAPTERINFO {
                hAdapter: open.hAdapter,
                Type: KMTQAITYPE_ADAPTERADDRESS,
                pPrivateDriverData: (&raw mut address).cast(),
                PrivateDriverDataSize: size_of::<D3DKMT_ADAPTERADDRESS>() as u32,
            };
            let asked = D3DKMTQueryAdapterInfo(&mut query);
            let _ = D3DKMTCloseAdapter(&D3DKMT_CLOSEADAPTER {
                hAdapter: open.hAdapter,
            });
            asked.is_ok().then(|| {
                format!(
                    "0000:{:02x}:{:02x}.{:x}",
                    address.BusNumber, address.DeviceNumber, address.FunctionNumber
                )
            })
        }
    }
}

/// A device on one adapter, and that adapter.
#[derive(Clone)]
pub(crate) struct Gpu {
    pub adapter: Adapter,
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
}

impl Gpu {
    /// A device on `adapter`; without one, or where it gives none, on the system's software
    /// renderer, which captures as well.
    pub fn open(adapter: Option<&Listed>) -> Result<Self, String> {
        let hardware = match adapter {
            Some(listed) => device(Some(&listed.handle), D3D_DRIVER_TYPE_UNKNOWN)
                .map(|made| (listed.adapter.clone(), made)),
            None => device(None, D3D_DRIVER_TYPE_HARDWARE).map(|made| (unlisted(), made)),
        };
        let (adapter, (device, context)) = match hardware {
            Ok(made) => made,
            Err(refused) => {
                eprintln!("[Windows] {refused}; the software renderer captures");
                let made = self::device(None, D3D_DRIVER_TYPE_WARP)?;
                let adapter = Adapter {
                    name: "Microsoft Basic Render Driver".into(),
                    software: true,
                    ..unlisted()
                };
                (adapter, made)
            }
        };
        // The capture's own threads and the encoder's driver use the context beside this one's.
        share(&context);
        if let Ok(dxgi) = device.cast::<IDXGIDevice>() {
            // SAFETY: a hint; the copies of a capture go ahead of a game's drawing where it holds.
            let _ = unsafe { dxgi.SetGPUThreadPriority(7) };
        }
        Ok(Self {
            adapter,
            device,
            context,
        })
    }

    /// Whether the device is still there.
    ///
    /// # Errors
    /// Why it is not.
    pub fn standing(&self) -> Result<(), String> {
        // SAFETY: the call reads the device's state.
        unsafe { self.device.GetDeviceRemovedReason() }
            .map_err(|e| format!("{} was reset or removed: {e}", self.adapter.name))
    }
}

/// An adapter the system does not list.
fn unlisted() -> Adapter {
    Adapter {
        index: -1,
        name: "the default adapter".into(),
        vendor: 0,
        software: false,
    }
}

/// A device that shares its textures with the desktop's composition, of the video engine's kind
/// where the driver has one.
fn device(
    adapter: Option<&IDXGIAdapter1>,
    driver: D3D_DRIVER_TYPE,
) -> Result<(ID3D11Device, ID3D11DeviceContext), String> {
    let adapter = adapter
        .map(Interface::cast::<IDXGIAdapter>)
        .transpose()
        .map_err(|e| format!("the adapter is no IDXGIAdapter: {e}"))?;
    let bgra = D3D11_CREATE_DEVICE_BGRA_SUPPORT.0;
    let mut refused = String::new();
    for flags in [D3D11_CREATE_DEVICE_VIDEO_SUPPORT.0 | bgra, bgra] {
        let (mut device, mut context) = (None, None);
        // SAFETY: the call writes the two objects it is given room for.
        let made = unsafe {
            D3D11CreateDevice(
                adapter.as_ref(),
                driver,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_FLAG(flags),
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        };
        match (made, device, context) {
            (Ok(()), Some(device), Some(context)) => return Ok((device, context)),
            (Err(e), ..) => refused = format!("D3D11CreateDevice: {e}"),
            _ => refused = "D3D11CreateDevice gave no device".into(),
        }
    }
    Err(refused)
}

/// The hardware encoders of the adapter at `index`, asked once for each adapter, or why it has
/// none: NVENC on an NVIDIA one, and Media Foundation where that is not to be had.
pub(crate) fn probe(index: i32) -> ProbeAnswer {
    static PROBED: OnceLock<Mutex<HashMap<(i32, u32), ProbeAnswer>>> = OnceLock::new();
    let Some(listed) = at(index) else {
        return Err(("none", format!("there is no adapter {index}")));
    };
    let key = (listed.luid.HighPart, listed.luid.LowPart);
    let mut probed = PROBED.get_or_init(Mutex::default).lock().unwrap();
    if let Some(answer) = probed.get(&key) {
        return answer.clone();
    }
    let answer = listed.encoders();
    // Sessions come free again; whatever else keeps an encoder away stays.
    if matches!(&answer, Err((_, e)) if e == SESSIONS_TAKEN) {
        return answer;
    }
    match &answer {
        Ok(served) => {
            let names: Vec<&str> = served.iter().map(|(codec, ..)| codec.display()).collect();
            println!(
                "[pixelflux] {} encodes {} on {}.",
                listed.adapter.name,
                names.join(", "),
                served.first().map_or("nothing", |(_, backend, _)| backend)
            );
        }
        Err((_, e)) => println!("[pixelflux] {} encodes nothing: {e}.", listed.adapter.name),
    }
    probed.insert(key, answer.clone());
    answer
}

/// Whether the adapter at `index` encodes `codec`, or may once a session comes free. JPEG, which
/// none does, stays with whichever adapter captures.
pub(crate) fn encodes(index: i32, codec: Codec) -> bool {
    codec == Codec::Jpeg
        || match probe(index) {
            Ok(served) => served.iter().any(|(served, ..)| *served == codec),
            Err((_, e)) => e == SESSIONS_TAKEN,
        }
}

impl Listed {
    /// What the adapter encodes, through the first interface that opens a session on it.
    fn encoders(&self) -> ProbeAnswer {
        let none = || Err(("none", format!("no encoder runs on {}", self.adapter.name)));
        if self.adapter.software {
            return none();
        }
        let mut nvenc = None;
        if self.adapter.vendor == NVIDIA {
            let probed = device(Some(&self.handle), D3D_DRIVER_TYPE_UNKNOWN)
                .and_then(|(device, _)| d3d11::probe_codecs(&device));
            match probed {
                Ok(served) => {
                    return Ok(served
                        .into_iter()
                        .map(|(codec, formats)| (codec, "nvenc", formats))
                        .collect());
                }
                Err(e) if e == SESSIONS_TAKEN => return Err(("nvenc", e)),
                Err(e) => nvenc = Some(Err(("nvenc", e))),
            }
        }
        if !mediafoundation::offered(self.luid) {
            return nvenc.unwrap_or_else(none);
        }
        let served = self
            .shared_device()
            .and_then(|device| {
                mediafoundation::probe_codecs(&device, self.luid, self.adapter.vendor)
            })
            .map_err(|e| (MEDIA_FOUNDATION, e))?;
        Ok(served
            .into_iter()
            .map(|codec| (codec, MEDIA_FOUNDATION, Formats::default()))
            .collect())
    }

    /// A device of the adapter's for an encoder, whose threads use its context beside the caller's.
    fn shared_device(&self) -> Result<ID3D11Device, String> {
        let (device, context) = device(Some(&self.handle), D3D_DRIVER_TYPE_UNKNOWN)?;
        share(&context);
        Ok(device)
    }
}

/// Let more than one thread use `context`.
fn share(context: &ID3D11DeviceContext) {
    if let Ok(threads) = context.cast::<ID3D11Multithread>() {
        // SAFETY: a switch of the context's.
        let _ = unsafe { threads.SetMultithreadProtected(true) };
    }
}

/// The adapter `device` is on.
fn of_device(device: &ID3D11Device) -> Option<Listed> {
    let handle = device
        .cast::<IDXGIDevice>()
        // SAFETY: the call asks the device for its adapter.
        .and_then(|dxgi| unsafe { dxgi.GetAdapter() })
        .and_then(|adapter| adapter.cast())
        .ok()?;
    listed(handle, 0)
}

/// The `ID3D11Device` a texture source of `FrameSource` points at.
fn borrowed(device: &*mut c_void) -> Result<&ID3D11Device, String> {
    // SAFETY: the source of a capture's frames is its live `ID3D11Device`.
    unsafe { ID3D11Device::from_raw_borrowed(device) }
        .ok_or_else(|| "the capture has no device".into())
}

/// A Media Foundation session for frames of `source`, and its adapter's name: on the device the
/// textures of a capture lie on, or for host frames on one of the adapter `index`.
///
/// # Errors
/// All [`MediaFoundationEncoder::new`] is refused for.
pub(crate) fn open_media_foundation(
    settings: &CaptureSettings,
    source: FrameSource,
    index: i32,
) -> Result<(MediaFoundationEncoder, String), String> {
    let (listed, device) = match source {
        FrameSource::Texture { device } => {
            let device = borrowed(&device.cast_mut())?.clone();
            let listed = of_device(&device).ok_or("the capture's device has no adapter")?;
            (listed, device)
        }
        FrameSource::Host { .. } => {
            let listed = at(index).ok_or_else(|| format!("there is no adapter {index}"))?;
            let device = listed.shared_device()?;
            (listed, device)
        }
    };
    MediaFoundationEncoder::new(settings, &device, listed.luid, listed.adapter.vendor)
        .map(|session| (session, listed.adapter.name))
}

/// An NVENC session on the device a capture's textures lie on, for `FrameSource::Texture`.
///
/// # Errors
/// All [`TextureEncoder::new`] is refused for.
pub(crate) fn open_texture_encoder(
    settings: &CaptureSettings,
    device: *const c_void,
) -> Result<TextureEncoder, String> {
    let device = &device.cast_mut();
    let device = borrowed(device)?;
    let name = of_device(device).map_or_else(String::new, |a| a.adapter.name);
    TextureEncoder::new(settings, device, name)
}
