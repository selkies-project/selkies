/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! How large the user has the system show text, in which the interface then stands as well.
//!
//! Desktops of Linux have it at the portal, which also tells of its changes. Windows keeps it in the
//! registry, and its user goes to another program to change it, so it is read again as a window comes
//! back to the front. macOS has no size for all programs.

use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};

use tokio::runtime::Handle;

use crate::painter::Painter;

/// Hears of the size as it changes.
pub struct TextSize {
    tx: Sender<f64>,
    rx: Receiver<f64>,
    /// The one that was taken last.
    known: f32,
    wake: Arc<Painter>,
}

impl TextSize {
    /// Asks for the size, and has `wake` wake the window's thread where it is another one later on.
    pub fn new(runtime: &Handle, wake: Arc<Painter>) -> Self {
        let (tx, rx) = channel();
        #[cfg(target_os = "linux")]
        runtime.spawn(portal::follow(tx.clone(), Arc::clone(&wake)));
        #[cfg(not(target_os = "linux"))]
        let _ = runtime;
        let size = Self {
            tx,
            rx,
            known: 1.0,
            wake,
        };
        size.look();
        size
    }

    /// Asks again where the system does not tell: a window came to the front.
    pub fn look(&self) {
        #[cfg(windows)]
        if self.tx.send(registry::size()).is_ok() {
            self.wake.wake();
        }
        #[cfg(not(windows))]
        let _ = (&self.tx, &self.wake);
    }

    /// The size, 1 as systems come, where it is another than before.
    pub fn take(&mut self) -> Option<f32> {
        let size = self.rx.try_iter().last()?;
        let size = if size.is_finite() { size } else { 1.0 }.clamp(0.5, 3.0) as f32;
        let new = (size - self.known).abs() > 0.001;
        self.known = size;
        new.then_some(size)
    }
}

#[cfg(target_os = "linux")]
mod portal {
    use std::sync::Arc;
    use std::sync::mpsc::Sender;

    use zbus::export::ordered_stream::OrderedStreamExt as _;
    use zbus::zvariant::{OwnedValue, Value};
    use zbus::{Connection, Proxy};

    use crate::painter::Painter;

    const GROUP: &str = "org.gnome.desktop.interface";
    const KEY: &str = "text-scaling-factor";

    /// Tells of the size now and with every change, for as long as anybody listens.
    pub(super) async fn follow(tx: Sender<f64>, wake: Arc<Painter>) {
        let tell = |size| {
            let told = tx.send(size).is_ok();
            wake.wake();
            told
        };
        if let Err(error) = ask(tell).await {
            log::debug!(target: "desktop", "the desktop tells no size for text: {error}");
        }
    }

    async fn ask(tell: impl Fn(f64) -> bool) -> zbus::Result<()> {
        let bus = Connection::session().await?;
        let path = "/org/freedesktop/portal/desktop";
        let settings = "org.freedesktop.portal.Settings";
        let portal = Proxy::new(&bus, "org.freedesktop.portal.Desktop", path, settings).await?;
        // Before the question, so that no change falls between the two.
        let mut changes = portal.receive_signal("SettingChanged").await?;
        let read = portal.call::<_, _, OwnedValue>("ReadOne", &(GROUP, KEY));
        let said = match read.await {
            Ok(said) => Some(said),
            // One before the second version of the interface.
            Err(_) => portal.call("Read", &(GROUP, KEY)).await.ok(),
        };
        if let Some(size) = said.as_deref().and_then(number)
            && !tell(size)
        {
            return Ok(());
        }
        while let Some(change) = changes.next().await {
            let body = change.body();
            let Ok((group, key, value)) = body.deserialize::<(&str, &str, Value<'_>)>() else {
                continue;
            };
            if (group, key) == (GROUP, KEY)
                && let Some(size) = number(&value)
                && !tell(size)
            {
                break;
            }
        }
        Ok(())
    }

    /// The number in `value`, which the older question wraps once more.
    pub(super) fn number(value: &Value<'_>) -> Option<f64> {
        match value {
            Value::F64(size) => Some(*size),
            Value::Value(inner) => number(inner),
            _ => None,
        }
    }
}

#[cfg(windows)]
mod registry {
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
    use windows_sys::w;

    /// The size as the system has it, which says nothing until its user first changed it.
    pub(super) fn size() -> f64 {
        let (mut percent, mut room) = (100_u32, size_of::<u32>() as u32);
        // SAFETY: the names end in zeros, and the answer has a place of the size that is said.
        let failed = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                w!("Software\\Microsoft\\Accessibility"),
                w!("TextScaleFactor"),
                RRF_RT_REG_DWORD,
                std::ptr::null_mut(),
                (&raw mut percent).cast(),
                &raw mut room,
            )
        };
        if failed == 0 {
            f64::from(percent) / 100.0
        } else {
            1.0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_size_is_taken_once_and_within_reason() {
        let (tx, rx) = channel();
        let told = tx.clone();
        let mut size = TextSize {
            tx,
            rx,
            known: 1.0,
            wake: Arc::default(),
        };
        let mut hear = |sizes: &[f64]| {
            sizes
                .iter()
                .for_each(|size| told.send(*size).expect("heard"));
            size.take()
        };
        assert_eq!(hear(&[]), None);
        assert_eq!(hear(&[1.0]), None, "as systems come");
        assert_eq!(hear(&[1.1, 1.25]), Some(1.25));
        assert_eq!(hear(&[1.25]), None);
        assert_eq!(hear(&[900.0]), Some(3.0));
        assert_eq!(hear(&[f64::NAN]), Some(1.0));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn both_ways_the_portal_answers_are_read() {
        use zbus::zvariant::Value;
        assert_eq!(portal::number(&Value::F64(1.5)), Some(1.5));
        let wrapped = Value::Value(Box::new(Value::F64(1.5)));
        assert_eq!(portal::number(&wrapped), Some(1.5));
        assert_eq!(portal::number(&Value::from("large")), None);
    }
}
