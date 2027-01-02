/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The two ends together: the source made in this process as the Frame Server makes it, fed through
//! the pipe, and the whole camera where this Windows has the service.

use std::io::ErrorKind::NotFound;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use selkies_winsec::acl;
use selkies_winsec::pipe::connect;
use windows::Win32::Foundation::{E_UNEXPECTED, ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFAttributes, IMFMediaEvent, IMFMediaEventGenerator, IMFMediaSource,
    IMFMediaStream, IMFMediaStream2, IMFSample, IMFSourceReader, MEMediaSample, MENewStream,
    MESourceStarted, MESourceStopped, MEStreamStarted, MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK, MF_E_INVALIDREQUEST,
    MF_E_NO_EVENTS_AVAILABLE, MF_E_SHUTDOWN, MF_EVENT_FLAG_NO_WAIT, MF_EVENT_TYPE,
    MF_MT_VIDEO_PRIMARIES, MF_MT_YUV_MATRIX, MF_STREAM_STATE_PAUSED, MF_STREAM_STATE_RUNNING,
    MF_STREAM_STATE_STOPPED, MFVideoPrimaries_SMPTE170M, MFVideoTransferMatrix_BT601,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{
    COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, IClassFactory,
};
use windows::Win32::System::LibraryLoader::LoadLibraryW;
use windows::Win32::System::Registry::{
    HKEY_LOCAL_MACHINE, REG_SZ, RRF_RT_REG_SZ, RegDeleteTreeW, RegGetValueW, RegSetKeyValueW,
};
use windows::core::{GUID, HRESULT, HSTRING, IUnknown, Interface, PWSTR, s, w};

use crate::client::{Camera, Feed, Missing, available};
use crate::library::{Library, Out, function, made, system};
use crate::picture::{self, Format, Size};
use crate::source::Activate;
use crate::{CLASS, CLASS_KEY, CLASS_TEXT, wire};

const PATIENCE: Duration = Duration::from_secs(10);

/// Whether this Windows has Media Foundation; a line where not.
fn ready() -> bool {
    // SAFETY: the test's own thread, which nothing else gave an apartment.
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let ready = Library::get();
    if let Err(error) = &ready {
        println!("skipped: no Media Foundation here: {error}");
    }
    ready.is_ok()
}

/// A link as Windows gives one.
const LINK: &str = r"\\?\SWD#VCAMDEVAPI#6FCF0A#{e5323777-f976-4f5b-9b55-b94699c46e44}\{FCEBBA03-9D13-4C13-9940-CC84FCD132D1}";

/// Give `activate` the link `link`, as the service does.
fn name(activate: &IMFActivate, link: &str) {
    let key = &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK;
    // SAFETY: a call on an object of this test, which copies the text.
    unsafe { activate.SetString(key, &HSTRING::from(link)).unwrap() };
}

/// A camera whose reader is this process, and the class as the service was told of it.
fn camera(size: Size) -> (Camera, IMFActivate) {
    let (told, camera) = camera_after(size, |_| Ok(LINK.to_string()));
    let activate = told.recv().unwrap().0;
    (camera.join().unwrap().unwrap(), activate)
}

/// An object any thread may call.
struct Shared(IMFActivate);

// SAFETY: the class of this crate, whose attributes are the system's free-threaded store.
unsafe impl Send for Shared {}

type Making = std::thread::JoinHandle<Result<Camera, String>>;

/// The class as the service has it, handed over while the camera is still being made, and the
/// camera, which knows its link once `link` returns.
fn camera_after(
    size: Size,
    link: impl FnOnce(&Feed) -> windows::core::Result<String> + Send + 'static,
) -> (mpsc::Receiver<Shared>, Making) {
    let (tell, told) = mpsc::channel();
    let me = acl::current_user().unwrap();
    let making = std::thread::spawn(move || {
        Camera::over(size, me, PATIENCE, move |feed| {
            let activate: IMFActivate = Activate::new()?.into();
            feed.describe(&activate.cast::<IMFAttributes>()?)?;
            name(&activate, LINK);
            tell.send(Shared(activate)).unwrap();
            Ok(((), link(feed)?))
        })
    });
    (told, making)
}

/// The next event of `from`, which has to come in time; `what` is waited for.
fn next_event(from: &IMFMediaEventGenerator, what: &str) -> IMFMediaEvent {
    let by = Instant::now() + PATIENCE;
    loop {
        // SAFETY: a call on an object of this test.
        match unsafe { from.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
            Err(error) if error.code() == MF_E_NO_EVENTS_AVAILABLE => {
                assert!(Instant::now() < by, "no event: {what}");
                std::thread::sleep(Duration::from_millis(2));
            }
            event => break event.unwrap(),
        }
    }
}

/// The next event of `from`, which has to be `kind` and come in time.
fn event<T: Interface>(from: &IMFMediaEventGenerator, kind: MF_EVENT_TYPE) -> Option<T> {
    let event = next_event(from, &format!("{kind:?}"));
    // SAFETY: calls on an object of this test; a value of type VT_UNKNOWN is an object.
    unsafe {
        assert_eq!(event.GetType().unwrap(), kind.0 as u32);
        event.GetStatus().unwrap().ok().unwrap();
        let value = event.GetValue().unwrap();
        IUnknown::try_from(&value).ok()?.cast().ok()
    }
}

/// What a sample holds, its rows without padding.
fn bytes(sample: &IMFSample) -> Vec<u8> {
    let (mut data, mut length) = (std::ptr::null_mut(), 0);
    // SAFETY: the memory is read between the lock and the unlock.
    unsafe {
        let (at, now) = (
            sample.GetSampleTime().unwrap(),
            Library::get().unwrap().time(),
        );
        let age = now - at;
        assert!((0..100_000_000).contains(&age), "stamped {at} at {now}");
        let buffer = sample.ConvertToContiguousBuffer().unwrap();
        buffer.Lock(&mut data, None, Some(&mut length)).unwrap();
        let bytes = std::slice::from_raw_parts(data, length as usize).to_vec();
        buffer.Unlock().unwrap();
        bytes
    }
}

/// `picture` as an application gets it in `format`.
fn packed(picture: &[u8], size: Size, format: Format) -> Vec<u8> {
    let mut out = vec![0; format.row(size) * format.rows(size)];
    assert!(picture::write(
        picture,
        size,
        format,
        &mut out,
        format.row(size)
    ));
    out
}

/// A picture no other `seed` gives.
fn pattern(size: Size, seed: u8) -> Vec<u8> {
    (0..size.bytes()).map(|i| (i % 191) as u8 ^ seed).collect()
}

struct Started {
    source: IMFMediaSource,
    stream: IMFMediaStream,
}

/// The source of `activate`, started in `format`.
fn start(activate: &IMFActivate, format: Format) -> Started {
    // SAFETY: calls on objects of this test and the system.
    unsafe {
        let source: IMFMediaSource = activate.ActivateObject().unwrap();
        let presentation = source.CreatePresentationDescriptor().unwrap();
        let (mut selected, mut stream) = (false.into(), None);
        presentation
            .GetStreamDescriptorByIndex(0, &mut selected, &mut stream)
            .unwrap();
        assert!(selected.as_bool());
        let types = stream.unwrap().GetMediaTypeHandler().unwrap();
        assert_eq!(types.GetMediaTypeCount().unwrap(), 2);
        let index = Format::ALL.iter().position(|f| *f == format).unwrap();
        let chosen = types.GetMediaTypeByIndex(index as u32).unwrap();
        types.SetCurrentMediaType(&chosen).unwrap();
        source
            .Start(&presentation, std::ptr::null(), &PROPVARIANT::default())
            .unwrap();
        let events = source.cast().unwrap();
        let stream: IMFMediaStream = event(&events, MENewStream).unwrap();
        event::<IUnknown>(&events, MESourceStarted);
        event::<IUnknown>(&stream.cast().unwrap(), MEStreamStarted);
        Started { source, stream }
    }
}

impl Started {
    fn next(&self) -> Vec<u8> {
        // SAFETY: a call on an object of this test.
        unsafe { self.stream.RequestSample(None).unwrap() };
        bytes(&event(&self.stream.cast().unwrap(), MEMediaSample).unwrap())
    }

    /// Ask until `wanted` comes.
    fn until(&self, wanted: &[u8], again: impl Fn()) {
        let by = Instant::now() + PATIENCE;
        while self.next() != wanted {
            assert!(Instant::now() < by, "the picture never came");
            again();
        }
    }
}

#[test]
fn a_picture_of_the_server_reaches_the_application_in_each_format() {
    if !ready() {
        return;
    }
    let size = Size::new(322, 180).unwrap();
    for format in Format::ALL {
        let (camera, activate) = camera(size);
        assert!(!camera.is_read());
        let started = start(&activate, format);
        started.until(&packed(&picture::black(size), size, format), || ());
        for seed in [1, 2, 3] {
            let picture = pattern(size, seed);
            camera.publish(&picture);
            started.until(&packed(&picture, size, format), || ());
        }
        assert!(camera.is_read());
        camera.publish(&pattern(size, 9)[1..]);
        let still = packed(&pattern(size, 3), size, format);
        assert_eq!(started.next(), still, "a wrong length changes nothing");
        drop(camera);
        started.until(&packed(&picture::black(size), size, format), || ());
        // SAFETY: a call on an object of this test.
        unsafe { started.source.Shutdown().unwrap() };
    }
}

#[test]
fn a_camera_that_was_closed_before_any_picture_came_is_not_read() {
    if !ready() {
        return;
    }
    let (camera, activate) = camera(Size::new(64, 48).unwrap());
    let started = start(&activate, Format::Nv12);
    let by = Instant::now() + PATIENCE;
    while !camera.is_read() {
        assert!(Instant::now() < by, "nobody reads");
        std::thread::sleep(Duration::from_millis(5));
    }
    // SAFETY: a call on an object of this test.
    unsafe { started.source.Shutdown().unwrap() };
    while camera.is_read() {
        assert!(Instant::now() < by, "a closed camera still counts as read");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_stopped_source_starts_again_and_one_shut_down_does_not() {
    if !ready() {
        return;
    }
    let size = Size::new(64, 48).unwrap();
    let (camera, activate) = camera(size);
    let started = start(&activate, Format::Nv12);
    // SAFETY: calls on objects of this test.
    unsafe {
        let presentation = started.source.CreatePresentationDescriptor().unwrap();
        started.source.Stop().unwrap();
        event::<IUnknown>(&started.source.cast().unwrap(), MESourceStopped);
        assert!(started.source.Stop().is_err(), "stopped twice");
        let asked = started.stream.RequestSample(None).unwrap_err();
        assert_eq!(asked.code(), MF_E_INVALIDREQUEST);
        assert!(started.source.Pause().is_err());
        let by = Instant::now() + PATIENCE;
        while camera.is_read() {
            assert!(Instant::now() < by, "a stopped camera still counts as read");
            camera.publish(&pattern(size, 4));
            std::thread::sleep(Duration::from_millis(5));
        }
        started
            .source
            .Start(&presentation, std::ptr::null(), &PROPVARIANT::default())
            .unwrap();
        let known = event::<IMFMediaStream>(&started.source.cast().unwrap(), MENewStream);
        assert!(known.is_some(), "announced anew after a stop");
        // The stream's own events: stopped, then started
        let stream = started.stream.cast().unwrap();
        event::<IUnknown>(
            &stream,
            windows::Win32::Media::MediaFoundation::MEStreamStopped,
        );
        event::<IUnknown>(&stream, MEStreamStarted);
        let picture = pattern(size, 5);
        started.until(&picture, || camera.publish(&picture));
        started.source.Shutdown().unwrap();
        let gone = started.source.CreatePresentationDescriptor().unwrap_err();
        assert_eq!(gone.code(), MF_E_SHUTDOWN);
        assert_eq!(
            started.stream.RequestSample(None).unwrap_err().code(),
            MF_E_SHUTDOWN
        );
    }
}

/// Who asked for a sample counts on it, and may never ask again: a request the stream has taken is
/// answered though the format changes or the stream pauses before its picture came.
#[test]
fn a_request_outlives_a_change_of_format_and_a_pause() {
    if !ready() {
        return;
    }
    // More than one tick answers
    const ASKED: usize = 4;
    let size = Size::new(64, 48).unwrap();
    let (_camera, activate) = camera(size);
    let started = start(&activate, Format::Nv12);
    let black = |format| packed(&picture::black(size), size, format);
    let events: IMFMediaEventGenerator = started.stream.cast().unwrap();
    // SAFETY: calls on objects of this test.
    unsafe {
        for _ in 0..ASKED {
            started.stream.RequestSample(None).unwrap();
        }
        let presentation = started.source.CreatePresentationDescriptor().unwrap();
        let (mut selected, mut stream) = (false.into(), None);
        presentation
            .GetStreamDescriptorByIndex(0, &mut selected, &mut stream)
            .unwrap();
        let types = stream.unwrap().GetMediaTypeHandler().unwrap();
        let index = Format::ALL.iter().position(|f| *f == Format::Yuy2).unwrap();
        types
            .SetCurrentMediaType(&types.GetMediaTypeByIndex(index as u32).unwrap())
            .unwrap();
        started
            .source
            .Start(&presentation, std::ptr::null(), &PROPVARIANT::default())
            .unwrap();
        // What comes before the stream's start is in the old format, and what comes after in the new
        let (mut format, mut answered) = (Format::Nv12, 0);
        while answered < ASKED {
            let event = next_event(&events, "a sample or the start");
            if event.GetType().unwrap() == MEStreamStarted.0 as u32 {
                format = Format::Yuy2;
                continue;
            }
            let sample = IUnknown::try_from(&event.GetValue().unwrap()).unwrap();
            assert_eq!(bytes(&sample.cast().unwrap()), black(format), "{answered}");
            answered += 1;
        }
        assert_eq!(format, Format::Yuy2);

        let stream: IMFMediaStream2 = started.stream.cast().unwrap();
        for _ in 0..ASKED {
            stream.RequestSample(None).unwrap();
        }
        stream.SetStreamState(MF_STREAM_STATE_PAUSED).unwrap();
        let asked = stream.RequestSample(None).unwrap_err();
        assert_eq!(asked.code(), MF_E_INVALIDREQUEST);
        stream.SetStreamState(MF_STREAM_STATE_RUNNING).unwrap();
        for _ in 0..ASKED {
            let sample = event::<IMFSample>(&events, MEMediaSample).unwrap();
            assert_eq!(bytes(&sample), black(Format::Yuy2));
        }

        // A stop does forget
        for _ in 0..ASKED {
            stream.RequestSample(None).unwrap();
        }
        stream.SetStreamState(MF_STREAM_STATE_STOPPED).unwrap();
        while events.GetEvent(MF_EVENT_FLAG_NO_WAIT).is_ok() {}
        stream.SetStreamState(MF_STREAM_STATE_RUNNING).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        let none = events.GetEvent(MF_EVENT_FLAG_NO_WAIT).unwrap_err();
        assert_eq!(none.code(), MF_E_NO_EVENTS_AVAILABLE);
        started.source.Shutdown().unwrap();
    }
}

/// The matrix alone is not enough: Windows' Camera app goes by the primaries.
#[test]
fn each_type_names_the_matrix_and_the_primaries_of_its_colors() {
    if !ready() {
        return;
    }
    let activate: IMFActivate = Activate::new().unwrap().into();
    // SAFETY: calls on objects of this test.
    unsafe {
        let source: IMFMediaSource = activate.ActivateObject().unwrap();
        let presentation = source.CreatePresentationDescriptor().unwrap();
        let (mut selected, mut stream) = (false.into(), None);
        presentation
            .GetStreamDescriptorByIndex(0, &mut selected, &mut stream)
            .unwrap();
        let types = stream.unwrap().GetMediaTypeHandler().unwrap();
        for index in 0..Format::ALL.len() as u32 {
            let kind = types.GetMediaTypeByIndex(index).unwrap();
            let named = |key| kind.GetUINT32(key).ok();
            let matrix = MFVideoTransferMatrix_BT601.0 as u32;
            let primaries = MFVideoPrimaries_SMPTE170M.0 as u32;
            assert_eq!(named(&MF_MT_YUV_MATRIX), Some(matrix), "type {index}");
            assert_eq!(
                named(&MF_MT_VIDEO_PRIMARIES),
                Some(primaries),
                "type {index}"
            );
        }
        source.Shutdown().unwrap();
    }
}

/// A copy of `activate` whose camera has the link `link`, or none.
fn copy(activate: &IMFActivate, link: Option<&str>) -> IMFActivate {
    let copy: IMFActivate = Activate::new().unwrap().into();
    // SAFETY: calls on objects of this test.
    unsafe {
        activate.CopyAllItems(&copy).unwrap();
        copy.DeleteItem(&MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK)
            .unwrap();
    }
    if let Some(link) = link {
        name(&copy, link);
    }
    copy
}

#[test]
fn only_the_servers_own_camera_is_served() {
    if !ready() {
        return;
    }
    let size = Size::new(64, 48).unwrap();
    let (camera, activate) = camera(size);
    let picture = pattern(size, 6);
    let other = LINK.replace("6FCF0A", "6FCF0B");
    let long = format!("{LINK}{}", "0".repeat(wire::LINK));
    for link in [Some(other.as_str()), None, Some("6FCF0A"), Some(&long)] {
        let started = start(&copy(&activate, link), Format::Nv12);
        for _ in 0..10 {
            camera.publish(&picture);
            assert_eq!(started.next(), picture::black(size), "{link:?}");
            assert!(!camera.is_read(), "{link:?}");
        }
        // SAFETY: a call on an object of this test.
        unsafe { started.source.Shutdown().unwrap() };
    }
    let old = copy(&activate, Some(LINK));
    // SAFETY: calls on objects of this test.
    unsafe {
        let key = GUID::from_u128(wire::VERSION_KEY);
        old.SetUINT32(&key, wire::VERSION - 1).unwrap();
        let old = start(&old, Format::Nv12);
        camera.publish(&picture);
        assert_eq!(old.next(), picture::black(size), "another version");
        old.source.Shutdown().unwrap();
    }
    let legacy = LINK.replace("e5323777-f976-4f5b", "65e8773d-8f56-11d0");
    for link in [LINK, &LINK.to_lowercase(), &legacy] {
        let own = start(&copy(&activate, Some(link)), Format::Nv12);
        own.until(&picture, || camera.publish(&picture));
        // SAFETY: as above.
        unsafe { own.source.Shutdown().unwrap() };
    }
}

/// The service may load the library and start it before the server is told its camera's link.
#[test]
fn a_library_that_comes_early_is_served_once_the_link_is_known() {
    if !ready() {
        return;
    }
    let size = Size::new(64, 48).unwrap();
    let (go, wait) = mpsc::channel::<()>();
    let early = pattern(size, 9);
    let (told, making) = camera_after(size, move |feed| {
        feed.shared.publish(&early);
        wait.recv().unwrap();
        Ok(LINK.to_string())
    });
    let activate = told.recv().unwrap().0;
    let own = start(&activate, Format::Nv12);
    let other = LINK.replace("6FCF0A", "6FCF0B");
    let other = start(&copy(&activate, Some(&other)), Format::Nv12);
    for _ in 0..5 {
        assert_eq!(own.next(), picture::black(size));
        assert_eq!(other.next(), picture::black(size));
    }
    go.send(()).unwrap();
    let camera = making.join().unwrap().unwrap();
    let picture = pattern(size, 7);
    own.until(&picture, || camera.publish(&picture));
    camera.publish(&picture);
    assert_eq!(other.next(), picture::black(size));
    for started in [own, other] {
        // SAFETY: a call on an object of this test.
        unsafe { started.source.Shutdown().unwrap() };
    }
}

#[test]
fn a_library_that_comes_early_gets_nothing_where_the_link_never_comes() {
    if !ready() {
        return;
    }
    let size = Size::new(64, 48).unwrap();
    let (go, wait) = mpsc::channel::<()>();
    let picture = pattern(size, 9);
    let (told, making) = camera_after(size, move |feed| {
        for _ in 0..10 {
            feed.shared.publish(&picture);
            let _ = wait.recv_timeout(Duration::from_millis(100));
        }
        Err(E_UNEXPECTED.into())
    });
    let activate = told.recv().unwrap().0;
    let early = start(&activate, Format::Nv12);
    while !making.is_finished() {
        assert_eq!(early.next(), picture::black(size));
    }
    drop(go);
    assert!(making.join().unwrap().is_err());
    let (mut name, mut length) = ([0; 64], 0);
    // SAFETY: a call on an object of this test, which writes into the two.
    unsafe {
        let key = GUID::from_u128(wire::PIPE_KEY);
        activate
            .GetString(&key, &mut name, Some(&mut length))
            .unwrap();
    }
    let name = String::from_utf16(&name[..length as usize]).unwrap();
    for number in 0..wire::PIPES {
        let path = wire::pipe_path(&name, number).unwrap();
        let by = Instant::now() + PATIENCE;
        while !matches!(connect(&path, &[], Instant::now()), Err(e) if e.kind() == NotFound) {
            assert!(Instant::now() < by, "pipe {number} is still there");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    for _ in 0..5 {
        assert_eq!(early.next(), picture::black(size));
    }
    // SAFETY: a call on an object of this test.
    unsafe { early.source.Shutdown().unwrap() };
}

/// Whether `gone` hears of the end of what is sent there, in time.
fn ends(gone: &mpsc::Receiver<()>) -> bool {
    gone.recv_timeout(PATIENCE) == Err(mpsc::RecvTimeoutError::Disconnected)
}

/// Windows may answer after the caller has given the camera up. It is taken out then, and the caller
/// was not held.
#[test]
fn a_camera_made_too_late_is_taken_out_again() {
    if !ready() {
        return;
    }
    let size = Size::new(64, 48).unwrap();
    let me = acl::current_user().unwrap();
    let (go, wait) = mpsc::channel::<()>();
    let (alive, gone) = mpsc::channel::<()>();
    let limit = Duration::from_millis(100);
    let asked = Instant::now();
    let late = Camera::over(size, me.clone(), limit, move |_| {
        let _ = wait.recv();
        Ok((alive, LINK.to_string()))
    });
    assert!(late.is_err());
    assert!((limit..PATIENCE).contains(&asked.elapsed()));
    assert!(gone.try_recv() == Err(mpsc::TryRecvError::Empty));
    drop(go);
    assert!(ends(&gone), "the late camera stays");
    // The answer and the end of the wait at the same moment, whichever is first
    for turn in 0..100 {
        let (alive, gone) = mpsc::channel::<()>();
        let limit = Duration::from_micros(turn * 40);
        drop(Camera::over(size, me.clone(), limit, move |_| {
            Ok((alive, LINK.to_string()))
        }));
        assert!(ends(&gone), "the camera of turn {turn} stays");
    }
}

/// Two sources of one camera at a time both get its pictures, and one that comes after a page
/// stopped is not shown the picture it left.
#[test]
fn two_sources_are_served_and_an_old_picture_is_not_shown() {
    if !ready() {
        return;
    }
    let size = Size::new(64, 48).unwrap();
    let (camera, activate) = camera(size);
    let picture = pattern(size, 8);
    let first = start(&activate, Format::Nv12);
    let second = start(&activate, Format::Yuy2);
    first.until(&picture, || camera.publish(&picture));
    second.until(&packed(&picture, size, Format::Yuy2), || {
        camera.publish(&picture);
    });
    std::thread::sleep(Duration::from_millis(1100));
    let late = start(&activate, Format::Nv12);
    for _ in 0..5 {
        assert_eq!(late.next(), picture::black(size));
    }
    for started in [first, second, late] {
        // SAFETY: a call on an object of this test.
        unsafe { started.source.Shutdown().unwrap() };
    }
}

/// The class told nothing, or nonsense, makes a black camera of the default size.
#[test]
fn a_camera_told_nonsense_is_black() {
    if !ready() {
        return;
    }
    let path = HSTRING::from(r"\\server\pipe\x");
    for told in [false, true] {
        let activate: IMFActivate = Activate::new().unwrap().into();
        if told {
            // SAFETY: calls on an object of this test.
            unsafe {
                activate
                    .SetUINT32(&GUID::from_u128(wire::VERSION_KEY), wire::VERSION)
                    .unwrap();
                activate
                    .SetUINT64(&GUID::from_u128(wire::SIZE_KEY), u64::MAX)
                    .unwrap();
                activate
                    .SetString(&GUID::from_u128(wire::PIPE_KEY), &path)
                    .unwrap();
                activate
                    .SetString(&GUID::from_u128(wire::OWNER_KEY), w!("S-1-5-18"))
                    .unwrap();
            }
        }
        let started = start(&activate, Format::Nv12);
        assert_eq!(started.next(), picture::black(Size::DEFAULT));
        // SAFETY: a call on an object of this test.
        unsafe { started.source.Shutdown().unwrap() };
    }
}

/// The library as it is installed, asked for the class the way COM asks.
#[test]
fn the_library_makes_the_class_it_is_registered_for() {
    type Get = unsafe extern "system" fn(*const GUID, *const GUID, Out) -> HRESULT;
    if !ready() {
        return;
    }
    let file = std::env::current_exe()
        .unwrap()
        .with_file_name("selkies-camera.dll");
    if !file.is_file() {
        println!("skipped: no {}", file.display());
        return;
    }
    // SAFETY: the library is this crate's, stays loaded, and has the function with this signature.
    let activate: IMFActivate = unsafe {
        let library = LoadLibraryW(&HSTRING::from(file.as_os_str())).unwrap();
        let get = function::<Get>(library, s!("DllGetClassObject")).unwrap();
        let factory =
            |class: GUID| made::<IClassFactory>(|out| get(&class, &IClassFactory::IID, out));
        assert!(factory(IClassFactory::IID).is_err(), "it has one class");
        let factory = factory(GUID::from_u128(CLASS)).unwrap();
        factory.CreateInstance(None::<&IUnknown>).unwrap()
    };
    let started = start(&activate, Format::Yuy2);
    let size = Size::DEFAULT;
    assert_eq!(
        started.next(),
        packed(&picture::black(size), size, Format::Yuy2)
    );
    // SAFETY: a call on an object of this test.
    unsafe { started.source.Shutdown().unwrap() };
}

/// The library's registration, made for a test and taken out with it.
struct Class(std::path::PathBuf);

impl Class {
    /// Register a copy of the library that lies beside this program, in a folder services read.
    fn register() -> Option<Class> {
        let library = std::env::current_exe()
            .ok()?
            .with_file_name("selkies-camera.dll");
        if !library.is_file() {
            println!("skipped: no {}", library.display());
            return None;
        }
        let folder = std::path::Path::new(&std::env::var_os("ProgramData")?)
            .join(format!("selkies-camera-test-{}", std::process::id()));
        std::fs::create_dir(&folder).ok()?;
        let class = Class(folder.join("selkies-camera.dll"));
        std::fs::copy(library, &class.0).unwrap();
        let path = class.0.to_string_lossy().into_owned();
        for (name, value) in [("", path.as_str()), ("ThreadingModel", "Both")] {
            let text: Vec<u16> = value.encode_utf16().chain([0]).collect();
            // SAFETY: the text is as long as said.
            let set = unsafe {
                RegSetKeyValueW(
                    HKEY_LOCAL_MACHINE,
                    &HSTRING::from(CLASS_KEY),
                    &HSTRING::from(name),
                    REG_SZ.0,
                    Some(text.as_ptr().cast()),
                    size_of_val(&text[..]) as u32,
                )
            };
            if set != ERROR_SUCCESS {
                println!("skipped: the class cannot be registered: {set:?}");
                return None;
            }
        }
        Some(class)
    }
}

impl Drop for Class {
    fn drop(&mut self) {
        let key = format!(r"SOFTWARE\Classes\CLSID\{CLASS_TEXT}");
        // SAFETY: the key is this test's.
        let _ = unsafe { RegDeleteTreeW(HKEY_LOCAL_MACHINE, &HSTRING::from(key)) };
        // The service may still have the library loaded, whose folder then stays.
        let _ = std::fs::remove_file(&self.0);
        let _ = self.0.parent().map(std::fs::remove_dir);
    }
}

/// The camera named `name` among those applications find.
fn find(name: &str) -> Option<IMFMediaSource> {
    type Enumerate = unsafe extern "system" fn(
        *mut std::ffi::c_void,
        *mut *mut Option<IMFActivate>,
        *mut u32,
    ) -> HRESULT;
    let wanted = Library::get().unwrap().attributes().unwrap();
    let (mut list, mut count) = (std::ptr::null_mut(), 0);
    // SAFETY: the calls are the system's by their declared types; each entry of the list is read
    // once, and its memory given back.
    unsafe {
        wanted
            .SetGUID(
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
            )
            .unwrap();
        let library = system(w!("mf.dll")).unwrap();
        let enumerate = function::<Enumerate>(library, s!("MFEnumDeviceSources")).unwrap();
        enumerate(wanted.as_raw(), &mut list, &mut count)
            .ok()
            .unwrap();
        let mut found = None;
        for i in 0..count as usize {
            let Some(device) = std::ptr::read(list.add(i)) else {
                continue;
            };
            let (mut text, mut length) = (PWSTR::null(), 0);
            let key = &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME;
            if device
                .GetAllocatedString(key, &mut text, &mut length)
                .is_ok()
            {
                let called = text.to_string().unwrap();
                CoTaskMemFree(Some(text.0.cast()));
                println!("camera: {called}");
                if called.starts_with(name) {
                    found = Some(device.ActivateObject().unwrap());
                }
            }
        }
        CoTaskMemFree(Some(list.cast()));
        found
    }
}

/// The whole way: the installer's registration, Windows' service, and an application that reads.
#[test]
fn an_application_finds_the_camera_and_reads_the_servers_pictures() {
    if !ready() {
        return;
    }
    // SAFETY: the call asks whether the value is there and writes nothing.
    let service = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!(r"SYSTEM\CurrentControlSet\Services\FrameServer"),
            w!("ImagePath"),
            RRF_RT_REG_SZ | windows::Win32::System::Registry::RRF_RT_REG_EXPAND_SZ,
            None,
            None,
            None,
        )
    };
    if service == ERROR_FILE_NOT_FOUND {
        println!("skipped: this Windows has no Camera Frame Server");
        return;
    }
    let mut _class = None;
    match available() {
        Err(Missing::Windows) => {
            println!("skipped: {}", Missing::Windows);
            return;
        }
        Err(Missing::Library) => {
            _class = Class::register();
            if _class.is_none() {
                return;
            }
        }
        Ok(()) => {}
    }
    let size = Size::new(640, 360).unwrap();
    let name = format!("Selkies test {}", std::process::id());
    let camera = match Camera::start(&name, size) {
        Err(error) if error.contains("Privacy") => {
            println!("skipped: {error}");
            return;
        }
        camera => camera.unwrap(),
    };
    let source = find(&name).expect("the camera is not in the list");
    type Read =
        unsafe extern "system" fn(*mut std::ffi::c_void, *mut std::ffi::c_void, Out) -> HRESULT;
    let picture = pattern(size, 7);
    // SAFETY: calls on the system's objects by their declared types.
    unsafe {
        let library = system(w!("mfreadwrite.dll")).unwrap();
        let read = function::<Read>(library, s!("MFCreateSourceReaderFromMediaSource")).unwrap();
        let reader: IMFSourceReader =
            made(|out| read(source.as_raw(), std::ptr::null_mut(), out)).unwrap();
        let by = Instant::now() + PATIENCE;
        loop {
            camera.publish(&picture);
            let (mut flags, mut sample) = (0, None);
            reader
                .ReadSample(0, 0, None, Some(&mut flags), None, Some(&mut sample))
                .unwrap();
            if sample.is_some_and(|sample: IMFSample| bytes(&sample) == picture) {
                break;
            }
            assert!(Instant::now() < by, "the picture never came");
        }
        assert!(camera.is_read());
        drop(reader);
        let _ = source.Shutdown();
    }
    drop(camera);
    assert!(find(&name).is_none(), "the camera outlives the server's");
}
