/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The driver as Windows runs it: installed, plugged into, read, and shaken as a server and a game
//! do it, and gone with whoever held it. Each test is ignored, as each needs an administrator and a
//! machine that may be given a driver; driver/tests/check.ps1 runs them by name, in their order.
#![cfg(windows)]

use std::fs::File;
use std::io::{Read, Write};
use std::os::windows::io::AsRawHandle;
use std::process::Command;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use selkies_pads::{
    INTERFACE, IOCTL_OUTPUT, IOCTL_PLUG, IOCTL_STATE, IOCTL_UNPLUG, Kind, LONGEST_REPORT,
    OUTPUT_SIZE, Output, dualshock4, plug, state, unplug, xbox,
};
use windows::Win32::Devices::HumanInterfaceDevice::{
    HIDD_ATTRIBUTES, HidD_GetAttributes, HidD_GetFeature, HidD_GetHidGuid,
};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::UI::Input::XboxController::{
    XINPUT_GAMEPAD_A, XINPUT_STATE, XINPUT_VIBRATION, XInputGetState, XInputSetState,
};

use selkies_pads::device::{self, Until};

/// The server's own command, which finds the package beside this program as beside the server.
#[path = "../../selkies/src/commands/pads.rs"]
mod command;

const ANSWER: Until<'static> = Until::Passed(Duration::from_secs(2));
/// How long Windows may take to bring a device up or down.
const PATIENCE: Duration = Duration::from_secs(20);

/// Wait until `there` has something.
fn wait<T>(what: &str, mut there: impl FnMut() -> Option<T>) -> T {
    let end = Instant::now() + PATIENCE;
    loop {
        if let Some(found) = there() {
            return found;
        }
        assert!(Instant::now() < end, "in {PATIENCE:?}: {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn open_driver() -> File {
    let path = device::interface(INTERFACE).expect("the driver is installed");
    device::open(&path).expect("the driver's device opens")
}

fn send(driver: &File, code: u32, message: &[u8]) -> std::io::Result<usize> {
    device::request(driver, code, message, &mut [], ANSWER)
}

fn open_pad(path: &str) -> Option<File> {
    File::options().read(true).write(true).open(path).ok()
}

/// The HID devices of `kind`, each with its path and opened to read and write.
fn gamepads(kind: Kind) -> Vec<(String, File)> {
    let wanted = kind.device();
    // SAFETY: the class is written, and the attributes say their size.
    let class = unsafe { HidD_GetHidGuid() }.to_u128();
    let there = device::interfaces(class).into_iter().filter_map(|path| {
        let file = open_pad(&path)?;
        let mut is = HIDD_ATTRIBUTES {
            Size: size_of::<HIDD_ATTRIBUTES>() as u32,
            ..Default::default()
        };
        // SAFETY: the handle is open, and the attributes say their size.
        let read = unsafe { HidD_GetAttributes(HANDLE(file.as_raw_handle()), &mut is) };
        (read && is.VendorID == wanted.vendor && is.ProductID == wanted.product)
            .then_some((path, file))
    });
    there.collect()
}

/// Wait until no gamepad of the driver's is there.
fn gone() {
    for kind in [Kind::Xbox, Kind::DualShock4] {
        wait("the gamepad goes", || {
            gamepads(kind).is_empty().then_some(())
        });
    }
}

/// Whether Windows brings the filter that makes an Xbox pad one of XInput's, which Server lacks.
fn has_xinput_filter() -> bool {
    let windows = std::env::var("SystemRoot").unwrap();
    std::path::Path::new(&windows)
        .join("INF\\xinputhid.inf")
        .is_file()
}

/// The report `wanted` as a game reads it, sent until it comes. The reader has a handle of its own:
/// Windows does one thing at a time on a handle that was opened to wait.
fn read_back(driver: &File, path: &str, wanted: &[u8]) {
    let mut reader = open_pad(path).unwrap();
    let (tell, told) = mpsc::channel();
    let size = wanted.len();
    std::thread::spawn(move || {
        let mut report = vec![0; size];
        while reader.read_exact(&mut report).is_ok() && tell.send(report.clone()).is_ok() {}
    });
    let mut buffer = [0; 1 + LONGEST_REPORT];
    let message = state(0, wanted, &mut buffer);
    wait("a game reads the state", || {
        send(driver, IOCTL_STATE, message).unwrap();
        told.try_iter().find(|report| report == wanted)
    });
}

/// What the driver says a game set, once `game` set it.
fn heard(driver: &File, game: impl FnOnce()) -> Output {
    std::thread::scope(|scope| {
        let hears = scope.spawn(|| {
            let mut output = [0; OUTPUT_SIZE];
            let size = device::request(driver, IOCTL_OUTPUT, &[], &mut output, ANSWER);
            Output::from_bytes(&output[..size.unwrap()]).unwrap()
        });
        game();
        hears.join().unwrap()
    })
}

fn run(words: &[&str]) {
    let words: Vec<String> = words.iter().map(ToString::to_string).collect();
    assert_eq!(
        command::main(&words, "selkies pads", || false),
        0,
        "{words:?}"
    );
}

#[test]
#[ignore = "installs the driver that lies in driver beside this program"]
fn step_1_install() {
    let user = std::env::var("USERNAME").unwrap();
    run(&["install", "--user", &user]);
    wait("the device comes", || device::interface(INTERFACE));
}

#[test]
#[ignore = "requires the driver installed"]
fn step_2_an_xbox_pad_is_read_and_shaken() {
    let driver = open_driver();
    send(&driver, IOCTL_PLUG, &plug(0, Kind::Xbox)).unwrap();
    let held = xbox::Controls {
        buttons: XINPUT_GAMEPAD_A.0,
        triggers: [255, 0],
        left: [32767, 0],
        right: [0, -32768],
    };
    let report = xbox::input(&held);
    let strong = Some((255, 127));
    if has_xinput_filter() {
        let mut buffer = [0; 1 + LONGEST_REPORT];
        let message = state(0, &report, &mut buffer);
        let index = wait("XInput has the pad", || {
            send(&driver, IOCTL_STATE, message).unwrap();
            (0..4).find(|index| {
                let mut now = XINPUT_STATE::default();
                // SAFETY: the state outlives the call.
                let read = unsafe { XInputGetState(*index, &mut now) } == 0;
                let pad = now.Gamepad;
                read && pad.wButtons == XINPUT_GAMEPAD_A
                    && (pad.bLeftTrigger, pad.sThumbLX, pad.sThumbRY) == (255, 32767, -32768)
            })
        });
        let output = heard(&driver, || {
            let levels = XINPUT_VIBRATION {
                wLeftMotorSpeed: 65535,
                wRightMotorSpeed: 32767,
            };
            // SAFETY: the levels outlive the call.
            assert_eq!(unsafe { XInputSetState(index, &levels) }, 0);
        });
        let (large, small) = output.motors.expect("the motors are set");
        assert!(large > 240 && (110..145).contains(&small), "{output:?}");
    } else {
        println!("NOT CHECKED: XInput, whose filter for HID pads this Windows does not have");
        let (path, mut pad) = wait("the pad comes", || gamepads(Kind::Xbox).pop());
        read_back(&driver, &path, &report);
        let output = heard(&driver, || {
            let shake = [xbox::OUTPUT, 0x0f, 0, 0, 100, 50, 255, 0, 0];
            pad.write_all(&shake).unwrap();
        });
        assert_eq!(output.motors, strong);
    }
    send(&driver, IOCTL_UNPLUG, &unplug(0)).unwrap();
    gone();
}

#[test]
#[ignore = "requires the driver installed"]
fn step_3_a_dualshock_4_is_read_shaken_and_lit() {
    let driver = open_driver();
    send(&driver, IOCTL_PLUG, &plug(0, Kind::DualShock4)).unwrap();
    let (path, mut pad) = wait("the pad comes", || gamepads(Kind::DualShock4).pop());
    let mut report = [0; dualshock4::INPUT_SIZE];
    report[..10].copy_from_slice(&[1, 0x80, 0x7f, 0, 255, 0x28, 0, 2, 9, 200]);
    report[13] = 0x5a;
    read_back(&driver, &path, &report);

    for number in [0x02, 0x12, 0xa3] {
        let wanted = Kind::DualShock4.feature(0, number).unwrap();
        let mut feature = vec![0; dualshock4::INPUT_SIZE];
        feature[0] = number;
        // SAFETY: the buffer is as long as it says.
        let read = unsafe {
            HidD_GetFeature(
                HANDLE(pad.as_raw_handle()),
                feature.as_mut_ptr().cast(),
                feature.len() as u32,
            )
        };
        assert!(read, "feature {number:#x}");
        // The address has the number of the pad's place in it, whichever this one got.
        let from = if number == 0x12 { 2 } else { 1 };
        let size = wanted.bytes().len();
        assert_eq!(feature[from..size], wanted.bytes()[from..], "{number:#x}");
    }

    let output = heard(&driver, || {
        let mut set = [0; dualshock4::OUTPUT_SIZE];
        set[..9].copy_from_slice(&[dualshock4::OUTPUT, 3, 0, 0, 10, 20, 1, 2, 3]);
        pad.write_all(&set).unwrap();
    });
    assert_eq!(
        (output.motors, output.light),
        (Some((20, 10)), Some([1, 2, 3]))
    );
    drop(driver);
    gone();
}

/// The name the process that is to be killed runs its half under.
const HOLDS: &str = "SELKIES_PADS_HOLDS";

#[test]
#[ignore = "requires the driver installed"]
fn step_4_the_pads_go_with_a_process_that_is_killed() {
    if std::env::var_os(HOLDS).is_some() {
        let driver = open_driver();
        send(&driver, IOCTL_PLUG, &plug(0, Kind::Xbox)).unwrap();
        send(&driver, IOCTL_PLUG, &plug(1, Kind::DualShock4)).unwrap();
        std::thread::sleep(Duration::from_secs(120));
        return;
    }
    let mut server = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact"])
        .arg("step_4_the_pads_go_with_a_process_that_is_killed")
        .env(HOLDS, "1")
        .spawn()
        .unwrap();
    wait("both pads come", || {
        let both = [Kind::Xbox, Kind::DualShock4].map(|kind| gamepads(kind).len());
        (both == [1, 1]).then_some(())
    });
    server.kill().unwrap();
    server.wait().unwrap();
    gone();
}

/// Run by an account the driver was not installed for.
#[test]
#[ignore = "requires the driver installed, for another account"]
fn step_5_another_account_is_refused() {
    let path = device::interface(INTERFACE).expect("the driver is installed");
    // And a name below it, which Windows holds to the device's list only where it is told to
    for path in [path.clone(), format!("{path}\\below")] {
        let error = device::open(&path).expect_err("the device is another account's");
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied, "{path}");
    }
}

#[test]
#[ignore = "removes the driver"]
fn step_6_uninstall() {
    run(&["uninstall"]);
    wait("the device goes", || {
        device::interface(INTERFACE).is_none().then_some(())
    });
    gone();
    run(&["uninstall"]);
}
