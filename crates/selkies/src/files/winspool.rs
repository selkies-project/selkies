/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What Selkies asks of Windows' print spooler.
//!
//! The printer of the session has the driver every Windows brings to print into a PDF, and a local
//! port whose name is the path of a file ([`PORT_FILE`] in the print spool). A port of that kind
//! asks nobody for a name: the spooler writes each document into that one file, with the rights of
//! whoever prints. `selkies printer` ([`crate::commands::printer`]) makes both, and the server takes
//! the file away between two documents ([`super::printing::PrintQueue`]).
//!
//! A printer is known by its port and not by its name, which a user may change.

use std::path::Path;

use selkies_winsec::acl::Descriptor;
use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, HANDLE, WIN32_ERROR};
use windows::Win32::Graphics::Printing::{
    AddPrinterW, ClosePrinter, DRIVER_INFO_1W, DeletePrinter, EnumJobsW, EnumPortsW,
    EnumPrinterDriversW, EnumPrintersW, JOB_INFO_1W, JOB_STATUS_ERROR, JOB_STATUS_PRINTING,
    OpenPrinterW, PORT_INFO_1W, PRINTER_ACCESS_RIGHTS, PRINTER_ACCESS_USE, PRINTER_ALL_ACCESS,
    PRINTER_ATTRIBUTE_LOCAL, PRINTER_CONTROL_PURGE, PRINTER_DEFAULTSW, PRINTER_ENUM_LOCAL,
    PRINTER_HANDLE, PRINTER_INFO_2W, SERVER_ACCESS_ADMINISTER, SetPrinterW, XcvDataW,
};
use windows::Win32::Security::PSECURITY_DESCRIPTOR;
use windows::core::{Error, HSTRING, PCWSTR, PWSTR, Result, w};

/// The file in the print spool that the printer writes into; no document's name, so it is none until
/// the server has given it one.
pub const PORT_FILE: &str = "job.part";

/// The driver that writes a PDF, which Windows has as a feature of its own.
pub const DRIVER: &str = "Microsoft Print To PDF";

/// A printer and the port it writes to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Queue {
    pub name: String,
    pub port: String,
}

/// The name of the port that is [`PORT_FILE`] in `spool`: the path as a user writes it, since the
/// spooler takes a port for a link where the file it opened has another path than the port's name.
pub fn port_name(spool: &Path) -> String {
    let path = spool.join(PORT_FILE).to_string_lossy().into_owned();
    match path.strip_prefix(r"\\?\UNC\") {
        Some(share) => format!(r"\\{share}"),
        None => path.strip_prefix(r"\\?\").unwrap_or(&path).to_string(),
    }
}

/// Whether two ports are one, as Windows compares paths.
pub fn same_port(one: &str, other: &str) -> bool {
    one.to_lowercase() == other.to_lowercase()
}

/// A printer, the port monitor, or a job list that is open, closed as it goes.
struct Open(PRINTER_HANDLE);

impl Open {
    fn new(name: &str, access: PRINTER_ACCESS_RIGHTS) -> Result<Self> {
        let with = PRINTER_DEFAULTSW {
            DesiredAccess: access,
            ..Default::default()
        };
        let mut handle = PRINTER_HANDLE::default();
        // SAFETY: the name and the structure outlive the call.
        unsafe { OpenPrinterW(&HSTRING::from(name), &mut handle, Some(&raw const with))? };
        Ok(Self(handle))
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        // SAFETY: the handle is this value's own.
        let _ = unsafe { ClosePrinter(self.0) };
    }
}

/// What `read` makes of each structure `T` the spooler lists. `ask` is the call: it takes the room
/// there is, and says how much it needs and how many it wrote.
fn listed<T, R>(
    mut ask: impl FnMut(Option<&mut [u8]>, &mut u32, &mut u32) -> Result<()>,
    read: impl Fn(&T) -> R,
) -> Result<Vec<R>> {
    // Of eight bytes each, which every structure of the spooler's may stand on.
    let mut room: Vec<u64> = Vec::new();
    loop {
        let (mut needed, mut count) = (0, 0);
        let length = size_of_val(room.as_slice());
        // SAFETY: the bytes are the vector's own, and any of them is a byte.
        let bytes =
            unsafe { std::slice::from_raw_parts_mut(room.as_mut_ptr().cast::<u8>(), length) };
        match ask((length > 0).then_some(bytes), &mut needed, &mut count) {
            Ok(()) if length == 0 => return Ok(Vec::new()),
            Ok(()) => {
                // SAFETY: the spooler wrote that many of them at the start of the room, and their
                // strings lie behind them in it.
                let found = unsafe {
                    std::slice::from_raw_parts(room.as_ptr().cast::<T>(), count as usize)
                };
                return Ok(found.iter().map(read).collect());
            }
            // Again where the list grew between two calls.
            Err(error) if error.code() == ERROR_INSUFFICIENT_BUFFER.to_hresult() => {
                room = vec![0; (needed as usize).div_ceil(8).max(room.len() + 1)];
            }
            Err(error) => return Err(error),
        }
    }
}

/// A string of the spooler's, empty where there is none.
fn text(from: PWSTR) -> String {
    if from.is_null() {
        return String::new();
    }
    // SAFETY: the spooler ends its strings with a zero, and they live as long as the room of the list.
    String::from_utf16_lossy(unsafe { from.as_wide() })
}

/// The printers of this computer that this user may see.
pub fn printers() -> Result<Vec<Queue>> {
    listed(
        // SAFETY: the room is as long as it says.
        |room, needed, count| unsafe {
            EnumPrintersW(PRINTER_ENUM_LOCAL, PCWSTR::null(), 2, room, needed, count)
        },
        |found: &PRINTER_INFO_2W| Queue {
            name: text(found.pPrinterName),
            port: text(found.pPortName),
        },
    )
}

/// The ports of this computer.
pub fn ports() -> Result<Vec<String>> {
    listed(
        // SAFETY: the room is as long as it says.
        |room, needed, count| unsafe { EnumPortsW(PCWSTR::null(), 1, room, needed, count).ok() },
        |found: &PORT_INFO_1W| text(found.pName),
    )
}

/// Whether Windows has [`DRIVER`] ready.
pub fn has_driver() -> Result<bool> {
    let drivers = listed(
        // SAFETY: the room is as long as it says.
        |room, needed, count| unsafe {
            EnumPrinterDriversW(PCWSTR::null(), PCWSTR::null(), 1, room, needed, count)
        },
        |found: &DRIVER_INFO_1W| text(found.pName),
    )?;
    Ok(drivers.iter().any(|name| name.eq_ignore_ascii_case(DRIVER)))
}

/// Have the monitor of the local ports do `command` with the port `name`.
fn monitor(command: PCWSTR, name: &str) -> Result<()> {
    let monitor = Open::new(",XcvMonitor Local Port", SERVER_ACCESS_ADMINISTER)?;
    let name: Vec<u8> = name
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect();
    let (mut needed, mut status) = (0, 0);
    // SAFETY: what is passed outlives the call, and the handle is one of a port monitor.
    let asked = unsafe {
        XcvDataW(
            HANDLE(monitor.0.Value),
            command,
            Some(&name),
            None,
            &mut needed,
            Some(&raw mut status),
        )
    };
    if !asked.as_bool() {
        return Err(Error::from_thread());
    }
    WIN32_ERROR(status).ok()
}

/// Make the local port `name`. The folder of the file has to be there, and whoever asks has to be
/// let write in it: the spooler tries.
pub fn add_port(name: &str) -> Result<()> {
    monitor(w!("AddPort"), name)
}

/// Remove the local port `name`, which no printer may have any more.
pub fn delete_port(name: &str) -> Result<()> {
    monitor(w!("DeletePort"), name)
}

/// Make the printer `queue`, which `list` says who may print to.
pub fn add_printer(queue: &Queue, comment: &str, list: &Descriptor) -> Result<()> {
    let wide = |text: &str| -> Vec<u16> { text.encode_utf16().chain([0]).collect() };
    let mut texts = [&queue.name, &queue.port, DRIVER, comment, "winprint", "RAW"].map(wide);
    let [name, port, driver, comment, processor, datatype] =
        texts.each_mut().map(|text| PWSTR(text.as_mut_ptr()));
    let printer = PRINTER_INFO_2W {
        pPrinterName: name,
        pPortName: port,
        pDriverName: driver,
        pComment: comment,
        pPrintProcessor: processor,
        pDatatype: datatype,
        pSecurityDescriptor: PSECURITY_DESCRIPTOR(list.attributes().lpSecurityDescriptor),
        Attributes: PRINTER_ATTRIBUTE_LOCAL,
        ..Default::default()
    };
    // SAFETY: the structure is the one of this level, and what it points to outlives the call.
    let made = unsafe { AddPrinterW(PCWSTR::null(), 2, (&raw const printer).cast())? };
    drop(Open(PRINTER_HANDLE { Value: made.0 }));
    Ok(())
}

/// Remove the printer `name` with what waits in it, which would keep the printer until it is
/// printed.
pub fn delete_printer(name: &str) -> Result<()> {
    let printer = Open::new(name, PRINTER_ALL_ACCESS)?;
    // SAFETY: the handle is open.
    unsafe {
        SetPrinterW(printer.0, 0, None, PRINTER_CONTROL_PURGE)?;
        DeletePrinter(printer.0)
    }
}

/// The title of the document that is being written to `port`, where the spooler has it.
pub fn title_at(port: &str) -> Option<String> {
    let queue = printers()
        .ok()?
        .into_iter()
        .find(|queue| same_port(&queue.port, port))?;
    let printer = Open::new(&queue.name, PRINTER_ACCESS_USE).ok()?;
    let jobs = listed(
        // SAFETY: the room is as long as it says.
        |room, needed, count| unsafe { EnumJobsW(printer.0, 0, 64, 1, room, needed, count) },
        |job: &JOB_INFO_1W| (job.Status, text(job.pDocument)),
    );
    // One that waits for the port has met an error.
    let written =
        |status: u32| status & (JOB_STATUS_PRINTING | JOB_STATUS_ERROR) == JOB_STATUS_PRINTING;
    jobs.ok()?
        .into_iter()
        .find_map(|(status, title)| written(status).then_some(title))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_port_is_the_path_as_a_user_writes_it() {
        let of = |spool: &str| port_name(Path::new(spool));
        let port = r"C:\Users\u\AppData\Local\Selkies\print\job.part";
        assert_eq!(of(r"C:\Users\u\AppData\Local\Selkies\print"), port);
        assert_eq!(of(r"\\?\C:\Users\u\AppData\Local\Selkies\print"), port);
        assert_eq!(
            of(r"\\?\UNC\host\share\print"),
            r"\\host\share\print\job.part"
        );
        assert!(same_port(port, &port.to_uppercase()));
        assert!(!same_port(port, "PORTPROMPT:"));
    }

    /// The first call has no room, and a list may grow before the second.
    #[test]
    fn a_list_is_asked_for_until_it_fits() {
        let mut sizes = [8, 24, 24].into_iter();
        let found = listed(
            |room, needed, count| {
                *needed = sizes.next().unwrap();
                match room {
                    Some(room) if room.len() >= *needed as usize => {
                        room[0] = 7;
                        *count = 1;
                        Ok(())
                    }
                    _ => Err(ERROR_INSUFFICIENT_BUFFER.to_hresult().into()),
                }
            },
            |number: &u64| *number,
        );
        assert_eq!(found, Ok(vec![7]));
    }

    /// A spooler that runs answers each list; one that does not is an error and no crash.
    #[test]
    fn the_spooler_lists_what_it_has() {
        match (printers(), ports(), has_driver()) {
            (Ok(printers), Ok(ports), Ok(driver)) => {
                println!("{printers:?} {ports:?}, {DRIVER}: {driver}");
            }
            other => println!("the spooler does not answer: {other:?}"),
        }
        assert_eq!(title_at(r"C:\nobody\prints\here"), None);
    }
}
