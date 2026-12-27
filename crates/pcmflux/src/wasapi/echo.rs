/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Keeping a client's microphone out of the sound that is recorded for the clients.
//!
//! Windows has no way for a program to make a microphone, so the voice is played into an endpoint,
//! and whoever records that endpoint hears it back. Two things keep the ends apart: a recording of
//! everything the system plays but this process ([`client`]), which Windows 11 offers and Windows 10
//! version 22H2 as well, and the choice of the endpoint the voice goes into ([`choose`]).

use std::mem::ManuallyDrop;
use std::sync::mpsc::{Sender, channel};
use std::time::Duration;

use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{E_POINTER, ERROR_TIMEOUT};
use windows::Win32::Media::Audio::{
    AUDIOCLIENT_ACTIVATION_PARAMS, AUDIOCLIENT_ACTIVATION_PARAMS_0,
    AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK, AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS,
    ActivateAudioInterfaceAsync, DEVICE_STATE_ACTIVE, IActivateAudioInterfaceAsyncOperation,
    IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Impl,
    IAudioClient, IMMDeviceEnumerator, PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
    VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, eRender,
};
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
};
use windows::Win32::System::Com::{BLOB, STGM_READ};
use windows::Win32::System::Variant::VT_BLOB;
use windows::core::{Error, HRESULT, IUnknown, Interface, Ref, Result, implement};

use super::endpoint_id;

/// How long the audio service has to hand out a client.
const ACTIVATION: Duration = Duration::from_secs(5);

/// What the names of endpoints hold that carry sound to a recording device and to no speaker: a
/// name is the product's, the same in every language, behind a description that is not.
const CABLES: [&str; 3] = [
    "VB-Audio Virtual Cable",
    "VB-Audio Cable ",
    "Steam Streaming Microphone",
];

/// Told by the audio service, on a thread of its, that an activation is over.
#[implement(IActivateAudioInterfaceCompletionHandler)]
struct Activated(Sender<()>);

impl IActivateAudioInterfaceCompletionHandler_Impl for Activated_Impl {
    fn ActivateCompleted(&self, _: Ref<IActivateAudioInterfaceAsyncOperation>) -> Result<()> {
        let _ = self.0.send(());
        Ok(())
    }
}

/// A client of everything the system plays except what this process and its children do, whatever
/// endpoint it goes to.
pub(super) fn client() -> Result<IAudioClient> {
    let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: std::process::id(),
                ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
            },
        },
    };
    // Never dropped: that would free the parameters, which are no allocation of COM's.
    let variant = ManuallyDrop::new(PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                vt: VT_BLOB,
                Anonymous: PROPVARIANT_0_0_0 {
                    blob: BLOB {
                        cbSize: size_of_val(&params) as u32,
                        pBlobData: (&raw mut params).cast(),
                    },
                },
                ..Default::default()
            }),
        },
    });
    let (done, over) = channel();
    let handler: IActivateAudioInterfaceCompletionHandler = Activated(done).into();
    // SAFETY: the parameters outlive the activation, which is waited for, and the results are read
    // once it says that it is over.
    unsafe {
        let operation = ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&raw const *variant),
            &handler,
        )?;
        over.recv_timeout(ACTIVATION)
            .map_err(|_| Error::from(ERROR_TIMEOUT.to_hresult()))?;
        let (mut result, mut client) = (HRESULT(0), None::<IUnknown>);
        operation.GetActivateResult(&mut result, &mut client)?;
        result.ok()?;
        client.ok_or_else(|| Error::from(E_POINTER))?.cast()
    }
}

/// The endpoints of virtual cables, by ID, as the system lists them.
pub(super) fn cables(enumerator: &IMMDeviceEnumerator) -> Vec<String> {
    let named = |index: u32| -> Result<Option<String>> {
        // SAFETY: calls on live interfaces.
        unsafe {
            let device = enumerator
                .EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?
                .Item(index)?;
            let name = device
                .OpenPropertyStore(STGM_READ)?
                .GetValue(&PKEY_Device_FriendlyName)?
                .to_string();
            Ok(is_cable(&name).then(|| endpoint_id(&device)))
        }
    };
    // SAFETY: as above.
    let count = unsafe {
        enumerator
            .EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)
            .and_then(|all| all.GetCount())
            .unwrap_or(0)
    };
    (0..count)
        .filter_map(|index| named(index).ok().flatten())
        .collect()
}

/// Whether an endpoint of this name is a virtual cable's.
fn is_cable(name: &str) -> bool {
    CABLES.iter().any(|cable| name.contains(cable))
}

/// Where the voice goes: the first of `cables` that is not `recorded`, else the endpoint `default`,
/// where a listener at the machine hears it, unless that is the one recorded, which leaves none.
/// `recorded` is empty where the recording leaves this process out.
pub(super) fn choose<'a>(
    cables: &'a [String],
    recorded: &str,
    default: &'a str,
) -> Option<&'a str> {
    cables
        .iter()
        .map(String::as_str)
        .chain([default])
        .find(|endpoint| !endpoint.eq_ignore_ascii_case(recorded))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cable_is_known_by_its_product_in_every_language() {
        for name in [
            "CABLE Input (VB-Audio Virtual Cable)",
            "CABLE-A Input (VB-Audio Cable A)",
            "Lautsprecher (Steam Streaming Microphone)",
        ] {
            assert!(is_cable(name), "{name}");
        }
        for name in [
            "Speakers (Realtek(R) Audio)",
            "VoiceMeeter Input (VB-Audio VoiceMeeter VAIO)",
            "Speakers (Steam Streaming Speakers)",
            "",
        ] {
            assert!(!is_cable(name), "{name}");
        }
    }

    #[test]
    fn the_voice_never_goes_where_it_is_recorded() {
        let cables = ["cable".to_string(), "second".to_string()];
        assert_eq!(choose(&cables, "", "speakers"), Some("cable"));
        assert_eq!(choose(&cables, "speakers", "speakers"), Some("cable"));
        assert_eq!(choose(&cables, "cable", "cable"), Some("second"));
        assert_eq!(choose(&cables[..1], "cable", "cable"), None);
        assert_eq!(choose(&cables[..1], "CABLE", "cable"), None);
        assert_eq!(choose(&cables[..1], "cable", "speakers"), Some("speakers"));
        assert_eq!(choose(&[], "speakers", "speakers"), None);
        assert_eq!(choose(&[], "", "speakers"), Some("speakers"));
    }
}
