/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The display agent's platform-free core: which output is a Virtual Display Driver
//! output, and the saved layout it restores.
//!
//! The agent exists because promoting a virtual display to primary is a privileged,
//! machine-wide change, while Selkies capture must run inside the user's interactive
//! session. The agent does only the promotion and its reversal - it snapshots every
//! output once, promotes the `Root\MttVDD` output, and later puts each output back
//! exactly as saved - plus the extend and clone topologies the second-screen choices
//! switch between. It never installs a driver and never changes a physical output's
//! mode on its own initiative - only to restore the snapshot.

/// The pipe a serving agent listens on.
pub const PIPE_NAME: &str = r"\\.\pipe\selkies-display-agent";

/// Send one command to a serving agent over its named pipe, returning the trimmed reply.
/// A reply line starting with `error:` is returned as an error, as are pipe failures.
pub fn send_command(command: &str) -> Result<String, String> {
    use std::io::{Read, Write};
    let mut pipe = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(PIPE_NAME)
        .map_err(|err| format!("the agent pipe could not be opened: {err}"))?;
    writeln!(pipe, "{command}").map_err(|err| format!("the command could not be sent: {err}"))?;
    let mut buffer = [0u8; 16384];
    match pipe.read(&mut buffer) {
        Ok(0) => Err("the agent sent no reply".to_string()),
        Ok(read) => {
            let reply = String::from_utf8_lossy(&buffer[..read])
                .trim_end_matches(['\r', '\n'])
                .to_string();
            if reply.starts_with("error:") {
                Err(reply)
            } else {
                Ok(reply)
            }
        }
        Err(err) => Err(format!("the reply could not be read: {err}")),
    }
}

/// The default snapshot file path, overridable through `SELKIES_DISPLAY_AGENT_STATE`.
pub fn default_state_path() -> std::path::PathBuf {
    if let Some(path) = std::env::var_os("SELKIES_DISPLAY_AGENT_STATE") {
        return std::path::PathBuf::from(path);
    }
    let root = std::env::var_os("ProgramData")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(r"C:\ProgramData"));
    root.join("Selkies").join("display-agent-state.txt")
}

/// The agent's Win32 operations, on Windows only.
#[cfg(target_os = "windows")]
pub mod win;

/// One Win32 output as the agent snapshots it.
#[derive(Clone, Debug, PartialEq)]
pub struct OutputRec {
    /// The GDI device name, such as `\\.\DISPLAY12`.
    pub name: String,
    /// The adapter hardware id Win32 reports for the output.
    pub hardware_id: String,
    /// The mode width in pixels.
    pub width: u32,
    /// The mode height in pixels.
    pub height: u32,
    /// The mode refresh rate in hertz.
    pub refresh_hz: u32,
    /// The desktop position's x coordinate.
    pub x: i32,
    /// The desktop position's y coordinate.
    pub y: i32,
    /// Whether this output is the primary display.
    pub primary: bool,
}

impl OutputRec {
    /// Whether this output belongs to the Virtual Display Driver.
    pub fn is_virtual_display_driver(&self) -> bool {
        is_virtual_display_driver_id(&self.hardware_id)
    }
}

/// Whether an adapter hardware id is the Virtual Display Driver's (`Root\MttVDD`).
pub fn is_virtual_display_driver_id(id: &str) -> bool {
    id.trim_end_matches('\0')
        .to_ascii_lowercase()
        .starts_with("root\\mttvdd")
}

/// Whether a reported `DeviceName` and a carried name are the same device: the
/// fixed-size field arrives NUL-padded, carried names are trimmed.
pub fn same_device_name(reported: &str, name: &str) -> bool {
    reported
        .trim_end_matches('\0')
        .eq_ignore_ascii_case(name.trim_end_matches('\0'))
}

/// The first Virtual Display Driver output in `outputs`, where one enumerates.
pub fn find_virtual_display(outputs: &[OutputRec]) -> Option<&OutputRec> {
    outputs.iter().find(|o| o.is_virtual_display_driver())
}

/// A saved display layout: every output as it was before the agent promoted anything.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Snapshot {
    /// Every output, in enumeration order.
    pub outputs: Vec<OutputRec>,
}

impl Snapshot {
    /// The saved primary output's name, where the snapshot has one.
    pub fn primary_name(&self) -> Option<&str> {
        self.outputs
            .iter()
            .find(|o| o.primary)
            .map(|o| o.name.as_str())
    }

    /// The snapshot as state-file text: one `output|...` line per output. Fails, and
    /// writes nothing the caller could mistake for a layout, where a name or hardware
    /// id holds a framing character (`|`, a newline, or NUL) the format cannot carry.
    pub fn serialize(&self) -> Result<String, String> {
        let mut text = String::from("selkies-display-agent-state v1\n");
        for o in &self.outputs {
            for field in [o.name.as_str(), o.hardware_id.as_str()] {
                if field.bytes().any(|b| matches!(b, b'|' | b'\n' | b'\r' | 0)) {
                    return Err(format!(
                        "snapshot field holds a framing character: {field:?}"
                    ));
                }
            }
            text.push_str(&format!(
                "output|{}|{}|{}|{}|{}|{}|{}|{}\n",
                o.name,
                o.hardware_id,
                o.width,
                o.height,
                o.refresh_hz,
                o.x,
                o.y,
                u8::from(o.primary)
            ));
        }
        Ok(text)
    }

    /// Parse state-file text from [`Snapshot::serialize`]. The header line and `output`
    /// lines are the whole format: any other line is refused rather than skipped, so a
    /// truncated or hand-edited state file cannot restore a layout it only partly saved.
    pub fn parse(text: &str) -> Result<Snapshot, String> {
        let mut outputs = Vec::new();
        for line in text.lines() {
            if line == "selkies-display-agent-state v1" {
                continue;
            }
            let Some(rest) = line.strip_prefix("output|") else {
                return Err(format!("malformed snapshot line: {line}"));
            };
            let fields: Vec<&str> = rest.split('|').collect();
            if fields.len() != 8 {
                return Err(format!("malformed snapshot line: {line}"));
            }
            fn num<T: std::str::FromStr>(value: &str) -> Result<T, String> {
                value
                    .parse()
                    .map_err(|_| format!("malformed snapshot value: {value}"))
            }
            outputs.push(OutputRec {
                name: fields[0].to_string(),
                hardware_id: fields[1].to_string(),
                width: num(fields[2])?,
                height: num(fields[3])?,
                refresh_hz: num(fields[4])?,
                x: num(fields[5])?,
                y: num(fields[6])?,
                primary: num::<u8>(fields[7])? != 0,
            });
        }
        if outputs.is_empty() {
            return Err("snapshot holds no outputs".to_string());
        }
        Ok(Snapshot { outputs })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(name: &str, hardware_id: &str, primary: bool) -> OutputRec {
        OutputRec {
            name: name.to_string(),
            hardware_id: hardware_id.to_string(),
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            x: 0,
            y: 0,
            primary,
        }
    }

    /// Only the Virtual Display Driver's hardware id, and no physical or other virtual
    /// adapter's, marks an output the agent may promote.
    #[test]
    fn only_the_virtual_display_drivers_hardware_id_is_virtual() {
        assert!(is_virtual_display_driver_id("Root\\MttVDD"));
        assert!(is_virtual_display_driver_id("root\\mttvdd\0\0"));
        assert!(!is_virtual_display_driver_id(
            "PCI\\VEN_1002&DEV_1901&SUBSYS_8DD0103C&REV_CA"
        ));
        assert!(!is_virtual_display_driver_id("Root\\reemon"));
        assert!(!is_virtual_display_driver_id("Root\\Parsec\\VDA"));
    }

    /// A NUL-padded reported device name is the trimmed name enumeration carries.
    #[test]
    fn a_padded_device_name_matches_the_trimmed_one() {
        assert!(same_device_name(
            "\\\\.\\DISPLAY12\0\0\0\0",
            "\\\\.\\DISPLAY12"
        ));
        assert!(same_device_name("\\\\.\\DISPLAY1", "\\\\.\\display1"));
        assert!(!same_device_name("\\\\.\\DISPLAY12\0", "\\\\.\\DISPLAY1"));
        assert!(!same_device_name("", "\\\\.\\DISPLAY12"));
    }

    /// A snapshot survives its state-file text, primary included.
    #[test]
    fn a_snapshot_round_trips_through_its_text() {
        let snapshot = Snapshot {
            outputs: vec![
                rec("\\\\.\\DISPLAY1", "PCI\\VEN_1002&DEV_1901", true),
                rec("\\\\.\\DISPLAY12", "Root\\MttVDD", false),
            ],
        };
        let text = snapshot.serialize().expect("the snapshot serializes");
        let parsed = Snapshot::parse(&text).expect("the snapshot parses");
        assert_eq!(parsed, snapshot);
        assert_eq!(parsed.primary_name(), Some("\\\\.\\DISPLAY1"));
    }

    /// A field holding a framing character is refused at write time instead of corrupting
    /// the saved layout, and the reader refuses lines it does not know.
    #[test]
    fn a_snapshot_field_with_a_framing_character_is_refused() {
        let bad = Snapshot {
            outputs: vec![rec("\\\\.\\DISPLAY|1", "Root\\MttVDD", true)],
        };
        assert!(bad.serialize().is_err());
        assert!(Snapshot::parse("selkies-display-agent-state v1\nbogus line\n").is_err());
        assert!(Snapshot::parse("output|\\\\.\\DISPLAY1|x\n").is_err());
    }

    /// The virtual output is found among physical ones, and none is found without one.
    #[test]
    fn the_virtual_output_is_found_among_physical_ones() {
        let outputs = vec![
            rec("\\\\.\\DISPLAY1", "PCI\\VEN_10DE&DEV_28A1", true),
            rec("\\\\.\\DISPLAY12", "Root\\MttVDD", false),
        ];
        assert_eq!(
            find_virtual_display(&outputs).map(|o| o.name.as_str()),
            Some("\\\\.\\DISPLAY12")
        );
        assert!(find_virtual_display(&outputs[..1]).is_none());
    }
}
