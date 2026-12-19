/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Ownership of one explicitly imported physical-device lease.
//!
//! [`Session`] joins the incremental USB/IP stream to a [`DeviceBackend`]. A
//! backend enumerates its real [`UsbDevice`] records and opens only the exact
//! bus id the client selected. The returned [`PhysicalDevice`] is the lease:
//! every transfer and cancellation goes to it, and closing consumes its
//! `release` once. There is no operating-system implementation in this crate;
//! the interfaces make physical status, rollback failure, and an unavailable
//! release answer representable instead of turning each into a success.
//!
//! Synchronous submissions encode their `RET_SUBMIT` immediately. Deferred
//! ones retain the original direction and buffer bound by sequence number
//! until [`Session::complete`] consumes a [`PendingCompletion`]. Cancellation
//! distinguishes a real `-ECONNRESET` from an already-finished request and
//! from another physical error. A canceled request may still report a queued
//! callback, which is consumed without a second submit; a request whose
//! cancellation did not happen remains eligible for its real completion.
//!
//! Replies are split into bounded [`TunnelBody::Data`] chunks, but tunnel ids,
//! credit, sockets, and scheduling belong to a transport outside this crate.

use std::collections::{HashMap, VecDeque};
use std::fmt;

use selkies_usb::CodecError;
use selkies_usb::tunnel::{ClosedOutcome, MAX_TUNNEL_DATA, TunnelBody};
use selkies_usb::usbip::{
    CmdSubmit, CmdUnlink, Direction, ImportReply, OpReply, OpRequest, RetSubmit, RetUnlink,
    UsbDevice, encode_reply, encode_ret_submit, encode_ret_unlink,
};

use crate::stream::{ClientMessage, StreamDecoder, StreamError};

/// The cancellation result USB/IP defines for a transfer actually canceled.
pub const CANCELED: i32 = -104;
/// The number of recently completed sequence names retained for duplicate checks.
const RECENT_COMPLETIONS: usize = 1024;
/// A nonzero USB/IP import status when the backend cannot open the selection.
const IMPORT_FAILED: u32 = 1;

/// The outcome a physical implementation gives one accepted transfer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhysicalCompletion {
    /// The physical URB status, including real negative error statuses.
    pub status: i32,
    /// The number of bytes the physical request says it moved.
    pub actual_length: i32,
    /// Bytes read by an `IN`; an `OUT` completion must leave this empty.
    pub data: Vec<u8>,
}

/// Whether a physical transfer finished during `submit` or will call back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Submission {
    /// The physical operation has already produced its genuine completion.
    Complete(PhysicalCompletion),
    /// The physical operation is outstanding and its completion arrives later.
    Pending,
}

/// A deferred physical completion and the sequence number its lease assigned.
///
/// The session consumes this value even when the original request was
/// canceled, so a backend need not retract a callback already in flight.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingCompletion {
    /// The sequence number originally passed to [`PhysicalDevice::submit`].
    pub seqnum: u32,
    /// The genuine physical result, including a zero-length or error result.
    pub completion: PhysicalCompletion,
}

/// An exclusive physical-device lease, opened for one exact user selection.
///
/// Implementations belong outside this crate. `release` consumes the lease so
/// its physical rollback cannot be invoked twice through this interface.
pub trait PhysicalDevice {
    /// Starts `submit`, which has the same `seqnum` the callback will carry.
    fn submit(&mut self, seqnum: u32, submit: &CmdSubmit) -> Submission;

    /// Cancels the outstanding target, returning `-104` only if cancellation
    /// actually happened and another physical error unchanged. While the
    /// session still has a pending entry, zero means its actual completion is
    /// still owed. Absence or earlier completion is reported with zero only
    /// when that pending entry no longer exists; no completion is fabricated.
    fn cancel(&mut self, target_seqnum: u32) -> i32;

    /// Rolls back physical claims and configuration, or reports why cleanup
    /// failed. Consuming the lease does not imply that this succeeds.
    fn release(self) -> Result<(), String>;
}

/// The source of real descriptors and exclusive physical-device leases.
///
/// Device Link exports control and interrupt HID transfers only. The common
/// URB header does not distinguish an interrupt endpoint from a bulk one, so a
/// physical backend enforces that scope from the selected device's actual
/// interface and endpoint descriptors rather than guessing from `ep`.
pub trait DeviceBackend {
    /// The lease implementation this backend opens.
    type Device: PhysicalDevice;

    /// Enumerates the descriptors the host actually has, preserving every
    /// interface record and its declared interface count.
    fn list_devices(&mut self) -> Result<Vec<UsbDevice>, String>;

    /// Opens only the exact `busid` selected by the user, returning its real
    /// descriptor and lease. A missing or busy id is an error, never a request
    /// to open a generic or guessed replacement.
    fn open(&mut self, busid: &str) -> Result<(UsbDevice, Self::Device), String>;
}

/// Why a session cannot produce a truthful protocol reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionError {
    /// The request stream was malformed or exceeded its fixed buffer.
    Stream(StreamError),
    /// A backend descriptor or physical completion cannot be encoded.
    Codec(CodecError),
    /// Device enumeration failed; an empty successful list would be a lie.
    DeviceListFailed(String),
    /// A transfer arrived before any physical lease was imported.
    NoDevice,
    /// A submit reused a sequence number still pending or recently completed.
    DuplicateSubmission(u32),
    /// A completion names no active or canceled submission known to the lease.
    UnknownCompletion(u32),
    /// Data or a callback arrived after release began.
    Closed,
    /// A non-data, non-close tunnel frame reached the USB/IP session layer.
    UnexpectedTunnelFrame,
}

impl fmt::Display for SessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SessionError::Stream(error) => error.fmt(f),
            SessionError::Codec(error) => error.fmt(f),
            SessionError::DeviceListFailed(error) => {
                write!(f, "device enumeration failed: {error}")
            }
            SessionError::NoDevice => f.write_str("a transfer arrived without an imported device"),
            SessionError::DuplicateSubmission(seqnum) => {
                write!(f, "submission sequence number {seqnum} was already used")
            }
            SessionError::UnknownCompletion(seqnum) => {
                write!(f, "completion sequence number {seqnum} is not pending")
            }
            SessionError::Closed => f.write_str("the Device Link session is closed"),
            SessionError::UnexpectedTunnelFrame => {
                f.write_str("the tunnel frame does not carry Device Link data or close")
            }
        }
    }
}

impl std::error::Error for SessionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            SessionError::Stream(error) => Some(error),
            SessionError::Codec(error) => Some(error),
            _ => None,
        }
    }
}

impl From<StreamError> for SessionError {
    fn from(error: StreamError) -> Self {
        SessionError::Stream(error)
    }
}

impl From<CodecError> for SessionError {
    fn from(error: CodecError) -> Self {
        SessionError::Codec(error)
    }
}

/// The original-wire context and ordered unlink results a deferred reply needs.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingTransfer {
    direction: Direction,
    transfer_buffer_length: i32,
    canceled: bool,
    unlinks: Vec<RetUnlink>,
}

/// One imported lease and all protocol state belonging to its client session.
///
/// `B` is a real host backend outside this crate. The generic keeps borrowing
/// and callback ownership explicit without requiring threads or a particular
/// asynchronous runtime in the protocol core. Duplicate checks are bounded:
/// pending names remain rejected, while completed names leave the deque after
/// `RECENT_COMPLETIONS` later completions so reuse and sequence wrap can proceed.
pub struct Session<B: DeviceBackend> {
    backend: B,
    stream: StreamDecoder,
    physical: Option<B::Device>,
    pending: HashMap<u32, PendingTransfer>,
    recent_completions: VecDeque<u32>,
    failed: bool,
    closed: Option<ClosedOutcome>,
    last_error: Option<String>,
}

impl<B: DeviceBackend> Session<B> {
    /// A disconnected session using `backend` for enumeration and exact opens.
    pub fn new(backend: B) -> Self {
        Session {
            backend,
            stream: StreamDecoder::new(),
            physical: None,
            pending: HashMap::new(),
            recent_completions: VecDeque::new(),
            failed: false,
            closed: None,
            last_error: None,
        }
    }

    /// The latest physical open or release error reported by the backend.
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// Handles one tunnel body, returning actual USB/IP reply data or the
    /// tunnel's actual close outcome. Open, credit, and peer-closed frames are
    /// transport concerns and are refused rather than treated as USB bytes.
    /// Every error fails the data plane; later calls return [`SessionError::Closed`].
    pub fn handle(&mut self, body: TunnelBody) -> Result<Vec<TunnelBody>, SessionError> {
        self.ensure_active()?;
        let result = match body {
            TunnelBody::Data(data) => self.handle_data(&data),
            TunnelBody::Close(_) => Ok(vec![self.close()]),
            _ => Err(SessionError::UnexpectedTunnelFrame),
        };
        if result.is_err() {
            self.failed = true;
        }
        result
    }

    /// Consumes a deferred callback and returns its real `RET_SUBMIT` followed
    /// by any unlink results that were waiting behind it.
    ///
    /// A genuinely canceled callback emits no second submit but still answers
    /// older deferred unlinks. Unknown callbacks and invalid completions fail
    /// the data plane; no later corrected callback can replace that failure.
    pub fn complete(
        &mut self,
        completion: PendingCompletion,
    ) -> Result<Vec<TunnelBody>, SessionError> {
        self.ensure_active()?;
        let result = self.complete_pending(completion);
        if result.is_err() {
            self.failed = true;
        }
        result
    }

    /// Validates one callback before changing its pending or completion state.
    fn complete_pending(
        &mut self,
        completion: PendingCompletion,
    ) -> Result<Vec<TunnelBody>, SessionError> {
        let (direction, transfer_buffer_length, canceled) = {
            let Some(pending) = self.pending.get(&completion.seqnum) else {
                return Err(SessionError::UnknownCompletion(completion.seqnum));
            };
            (
                pending.direction,
                pending.transfer_buffer_length,
                pending.canceled,
            )
        };
        if canceled {
            let pending = self
                .pending
                .remove(&completion.seqnum)
                .expect("the canceled transfer was just borrowed");
            self.remember_completion(completion.seqnum);
            return Ok(unlink_bodies(pending.unlinks));
        }
        let encoded = encode_completion(
            completion.seqnum,
            direction,
            transfer_buffer_length,
            completion.completion,
        )?;
        let pending = self
            .pending
            .remove(&completion.seqnum)
            .expect("the validated transfer was just borrowed");
        self.remember_completion(completion.seqnum);
        let mut replies = data_bodies(&encoded);
        replies.extend(unlink_bodies(pending.unlinks));
        Ok(replies)
    }

    /// Stops new work, consumes the physical lease's release exactly once, and
    /// reports only the outcome that release actually established.
    ///
    /// Repeating close returns the first outcome without releasing again. With
    /// no imported lease the honest outcome is [`ClosedOutcome::NoDevice`].
    pub fn close(&mut self) -> TunnelBody {
        if let Some(outcome) = self.closed {
            return TunnelBody::Closed(outcome);
        }
        self.closed = Some(ClosedOutcome::Unconfirmed);
        self.pending.clear();
        let outcome = match self.physical.take() {
            Some(physical) => match physical.release() {
                Ok(()) => ClosedOutcome::Released,
                Err(error) => {
                    self.last_error = Some(error);
                    ClosedOutcome::ReleaseFailed
                }
            },
            None => ClosedOutcome::NoDevice,
        };
        self.closed = Some(outcome);
        TunnelBody::Closed(outcome)
    }

    /// Closes after the physical side can no longer provide a release answer.
    ///
    /// The lease is dropped without calling a release whose result cannot be
    /// established, and the outcome is explicitly unconfirmed. A transport
    /// that still owns a working physical channel should call [`Session::close`]
    /// instead so cleanup really runs.
    pub fn close_unconfirmed(&mut self) -> TunnelBody {
        if let Some(outcome) = self.closed {
            return TunnelBody::Closed(outcome);
        }
        if self.physical.is_none() {
            return self.close();
        }
        self.closed = Some(ClosedOutcome::Unconfirmed);
        self.pending.clear();
        drop(self.physical.take());
        TunnelBody::Closed(ClosedOutcome::Unconfirmed)
    }

    /// Reassembles and dispatches all requests completed by these DATA bytes.
    /// An early message's replies are discarded if a later coalesced message
    /// fails, because that error closes the data plane instead of being skipped.
    fn handle_data(&mut self, data: &[u8]) -> Result<Vec<TunnelBody>, SessionError> {
        self.ensure_active()?;
        let mut chunk = data;
        let mut replies = Vec::new();
        loop {
            let messages = self.stream.push(chunk)?;
            chunk = &[];
            let count = messages.len();
            for message in messages {
                match message {
                    ClientMessage::Operation(request) => {
                        self.handle_operation(request, &mut replies)?;
                    }
                    ClientMessage::Urb(request) => match request {
                        selkies_usb::usbip::UrbRequest::Submit(submit) => {
                            self.handle_submit(&submit, &mut replies)?;
                        }
                        selkies_usb::usbip::UrbRequest::Unlink(unlink) => {
                            self.handle_unlink(&unlink, &mut replies)?;
                        }
                    },
                }
            }
            if count == 0 {
                return Ok(replies);
            }
        }
    }

    /// Lists real records or applies the one exact import the operation names.
    fn handle_operation(
        &mut self,
        request: OpRequest,
        replies: &mut Vec<TunnelBody>,
    ) -> Result<(), SessionError> {
        match request {
            OpRequest::DeviceList => {
                let devices = self
                    .backend
                    .list_devices()
                    .map_err(SessionError::DeviceListFailed)?;
                let encoded = encode_reply(&OpReply::DeviceList(devices))?;
                replies.extend(data_bodies(&encoded));
                Ok(())
            }
            OpRequest::Import { busid } => {
                if self.physical.is_some() {
                    let encoded =
                        encode_reply(&OpReply::Import(ImportReply::Failure(IMPORT_FAILED)))?;
                    replies.extend(data_bodies(&encoded));
                    return Ok(());
                }
                match self.backend.open(&busid) {
                    Err(error) => {
                        self.last_error = Some(error);
                        let encoded =
                            encode_reply(&OpReply::Import(ImportReply::Failure(IMPORT_FAILED)))?;
                        replies.extend(data_bodies(&encoded));
                        Ok(())
                    }
                    Ok((mut descriptor, physical)) => {
                        descriptor.interfaces.clear();
                        let import = OpReply::Import(ImportReply::Success(descriptor));
                        let encoded = match encode_reply(&import) {
                            Ok(encoded) => encoded,
                            Err(error) => {
                                self.physical = Some(physical);
                                self.close();
                                return Err(SessionError::Codec(error));
                            }
                        };
                        if let Err(error) = self.stream.enter_urb_phase() {
                            self.physical = Some(physical);
                            self.close();
                            return Err(SessionError::Stream(error));
                        }
                        self.physical = Some(physical);
                        replies.extend(data_bodies(&encoded));
                        Ok(())
                    }
                }
            }
        }
    }

    /// Submits to the physical lease and retains only deferred reply context.
    fn handle_submit(
        &mut self,
        submit: &CmdSubmit,
        replies: &mut Vec<TunnelBody>,
    ) -> Result<(), SessionError> {
        self.ensure_active()?;
        if self.physical.is_none() {
            return Err(SessionError::NoDevice);
        }
        if self.pending.contains_key(&submit.seqnum)
            || self.recent_completions.contains(&submit.seqnum)
        {
            return Err(SessionError::DuplicateSubmission(submit.seqnum));
        }
        let submission = match self.physical.as_mut() {
            Some(physical) => physical.submit(submit.seqnum, submit),
            None => return Err(SessionError::NoDevice),
        };
        match submission {
            Submission::Complete(completion) => {
                let encoded = encode_completion(
                    submit.seqnum,
                    submit.direction,
                    submit.transfer_buffer_length,
                    completion,
                )?;
                self.remember_completion(submit.seqnum);
                replies.extend(data_bodies(&encoded));
            }
            Submission::Pending => {
                self.pending.insert(
                    submit.seqnum,
                    PendingTransfer {
                        direction: submit.direction,
                        transfer_buffer_length: submit.transfer_buffer_length,
                        canceled: false,
                        unlinks: Vec::new(),
                    },
                );
            }
        }
        Ok(())
    }

    /// Converts physical cancellation into an immediate true-cancel result or
    /// queues every other result behind the pending target's real completion.
    fn handle_unlink(
        &mut self,
        unlink: &CmdUnlink,
        replies: &mut Vec<TunnelBody>,
    ) -> Result<(), SessionError> {
        self.ensure_active()?;
        if self.physical.is_none() {
            return Err(SessionError::NoDevice);
        }
        let Some(pending) = self.pending.get_mut(&unlink.unlink_seqnum) else {
            let encoded = encode_ret_unlink(&RetUnlink {
                seqnum: unlink.seqnum,
                status: 0,
            });
            replies.push(TunnelBody::Data(encoded));
            return Ok(());
        };
        if pending.canceled {
            let encoded = encode_ret_unlink(&RetUnlink {
                seqnum: unlink.seqnum,
                status: 0,
            });
            replies.push(TunnelBody::Data(encoded));
            return Ok(());
        }
        let status = match self.physical.as_mut() {
            Some(physical) => physical.cancel(unlink.unlink_seqnum),
            None => return Err(SessionError::NoDevice),
        };
        let result = RetUnlink {
            seqnum: unlink.seqnum,
            status,
        };
        if status == CANCELED {
            pending.canceled = true;
            replies.push(TunnelBody::Data(encode_ret_unlink(&result)));
        } else {
            pending.unlinks.push(result);
        }
        Ok(())
    }

    /// Retains one valid completion name, evicting the oldest beyond the bound.
    fn remember_completion(&mut self, seqnum: u32) {
        if self.recent_completions.len() == RECENT_COMPLETIONS {
            self.recent_completions.pop_front();
        }
        self.recent_completions.push_back(seqnum);
    }

    /// Rejects every new data-plane action after an error or close began.
    fn ensure_active(&self) -> Result<(), SessionError> {
        if self.failed || self.closed.is_some() {
            Err(SessionError::Closed)
        } else {
            Ok(())
        }
    }
}

/// Encodes one genuine physical result against its original submit's bounds.
fn encode_completion(
    seqnum: u32,
    direction: Direction,
    transfer_buffer_length: i32,
    completion: PhysicalCompletion,
) -> Result<Vec<u8>, CodecError> {
    encode_ret_submit(&RetSubmit {
        seqnum,
        direction,
        transfer_buffer_length,
        status: completion.status,
        actual_length: completion.actual_length,
        data: completion.data,
    })
}

/// Puts one encoded USB/IP reply onto the tunnel without exceeding DATA edges.
fn data_bodies(encoded: &[u8]) -> Vec<TunnelBody> {
    encoded
        .chunks(MAX_TUNNEL_DATA)
        .map(|chunk| TunnelBody::Data(chunk.to_vec()))
        .collect()
}

/// Encodes deferred unlink results in the order their requests arrived.
fn unlink_bodies(unlinks: Vec<RetUnlink>) -> Vec<TunnelBody> {
    unlinks
        .iter()
        .map(|unlink| TunnelBody::Data(encode_ret_unlink(unlink)))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::*;
    use selkies_usb::usbip::{
        UsbInterface, encode_cmd_submit, encode_cmd_unlink, encode_request, parse_reply,
        parse_ret_submit, parse_ret_unlink,
    };

    #[derive(Default)]
    struct FakeState {
        devices: Vec<UsbDevice>,
        list_error: Option<String>,
        open_error: Option<String>,
        opened: Vec<String>,
        submitted: Vec<u32>,
        canceled: Vec<u32>,
        cancel_results: HashMap<u32, i32>,
        immediate: HashMap<u32, PhysicalCompletion>,
        releases: usize,
        release_error: Option<String>,
    }

    #[derive(Clone)]
    struct FakeBackend(Rc<RefCell<FakeState>>);

    struct FakePhysical(Rc<RefCell<FakeState>>);

    impl DeviceBackend for FakeBackend {
        type Device = FakePhysical;

        fn list_devices(&mut self) -> Result<Vec<UsbDevice>, String> {
            let state = self.0.borrow();
            if let Some(error) = &state.list_error {
                return Err(error.clone());
            }
            Ok(state.devices.clone())
        }

        fn open(&mut self, busid: &str) -> Result<(UsbDevice, Self::Device), String> {
            let mut state = self.0.borrow_mut();
            state.opened.push(busid.to_owned());
            if let Some(error) = &state.open_error {
                return Err(error.clone());
            }
            let descriptor = state
                .devices
                .iter()
                .find(|device| device.busid == busid)
                .cloned()
                .ok_or_else(|| format!("no device at {busid}"))?;
            drop(state);
            Ok((descriptor, FakePhysical(self.0.clone())))
        }
    }

    impl PhysicalDevice for FakePhysical {
        fn submit(&mut self, seqnum: u32, _submit: &CmdSubmit) -> Submission {
            let mut state = self.0.borrow_mut();
            state.submitted.push(seqnum);
            match state.immediate.remove(&seqnum) {
                Some(completion) => Submission::Complete(completion),
                None => Submission::Pending,
            }
        }

        fn cancel(&mut self, target_seqnum: u32) -> i32 {
            let mut state = self.0.borrow_mut();
            state.canceled.push(target_seqnum);
            state
                .cancel_results
                .get(&target_seqnum)
                .copied()
                .unwrap_or(0)
        }

        fn release(self) -> Result<(), String> {
            let mut state = self.0.borrow_mut();
            state.releases += 1;
            match &state.release_error {
                Some(error) => Err(error.clone()),
                None => Ok(()),
            }
        }
    }

    /// One HID-like descriptor with two interface records worth preserving.
    fn descriptor(busid: &str) -> UsbDevice {
        UsbDevice {
            path: format!("/physical/{busid}"),
            busid: busid.to_owned(),
            busnum: 3,
            devnum: 2,
            speed: 3,
            vendor: 0x046d,
            product: 0xc52b,
            bcd_device: 0x1201,
            device_class: 0,
            device_subclass: 0,
            device_protocol: 0,
            configuration_value: 1,
            num_configurations: 1,
            num_interfaces: 2,
            interfaces: vec![
                UsbInterface {
                    class: 3,
                    subclass: 1,
                    protocol: 1,
                },
                UsbInterface {
                    class: 3,
                    subclass: 1,
                    protocol: 2,
                },
            ],
        }
    }

    /// A session whose only device implementation is this controllable fake.
    fn fake_session(devices: Vec<UsbDevice>) -> (Session<FakeBackend>, Rc<RefCell<FakeState>>) {
        let state = Rc::new(RefCell::new(FakeState {
            devices,
            ..FakeState::default()
        }));
        (Session::new(FakeBackend(state.clone())), state)
    }

    /// A non-control transfer suitable for the control/interrupt HID scope.
    fn transfer(seqnum: u32, direction: Direction, length: usize) -> CmdSubmit {
        CmdSubmit {
            seqnum,
            devid: 7,
            direction,
            ep: 1,
            transfer_flags: 0,
            transfer_buffer_length: i32::try_from(length).expect("test lengths fit"),
            start_frame: 0,
            number_of_packets: -1,
            interval: 8,
            setup: [0; 8],
            data: if direction == Direction::Out {
                vec![0x6b; length]
            } else {
                Vec::new()
            },
        }
    }

    /// Rejoins tunnel DATA chunks without changing their wire order.
    fn join_bodies(bodies: Vec<TunnelBody>) -> Vec<u8> {
        let mut encoded = Vec::new();
        for body in bodies {
            let TunnelBody::Data(chunk) = body else {
                panic!("a data operation did not produce data");
            };
            encoded.extend(chunk);
        }
        encoded
    }

    /// Sends raw bytes as one tunnel DATA body and rejoins all reply chunks.
    fn exchange(session: &mut Session<FakeBackend>, bytes: Vec<u8>) -> Vec<u8> {
        join_bodies(
            session
                .handle(TunnelBody::Data(bytes))
                .expect("the request succeeds"),
        )
    }

    /// Imports the exact fake bus id and returns its encoded reply.
    fn import(session: &mut Session<FakeBackend>, busid: &str) -> Vec<u8> {
        let request = encode_request(&OpRequest::Import {
            busid: busid.to_owned(),
        })
        .expect("an import encodes");
        exchange(session, request)
    }

    /// Sends one submit and rejoins its reply, if it completed immediately.
    fn submit(session: &mut Session<FakeBackend>, submit: &CmdSubmit) -> Vec<u8> {
        let request = encode_cmd_submit(submit).expect("a submit encodes");
        exchange(session, request)
    }

    /// Sends one unlink, asserting any reply carries its own request sequence.
    fn unlink(session: &mut Session<FakeBackend>, seqnum: u32, target: u32) -> Option<RetUnlink> {
        let request = encode_cmd_unlink(&CmdUnlink {
            seqnum,
            devid: 7,
            unlink_seqnum: target,
        });
        let encoded = exchange(session, request);
        if encoded.is_empty() {
            return None;
        }
        let ret = parse_ret_unlink(&encoded).expect("a RET_UNLINK parses");
        assert_eq!(ret.seqnum, seqnum);
        Some(ret)
    }

    /// Supplies one deferred callback to the session and rejoins its output.
    fn complete(
        session: &mut Session<FakeBackend>,
        seqnum: u32,
        completion: PhysicalCompletion,
    ) -> Result<Vec<u8>, SessionError> {
        let bodies = session.complete(PendingCompletion { seqnum, completion })?;
        Ok(join_bodies(bodies))
    }

    #[test]
    fn device_lists_preserve_real_descriptors_and_interface_records() {
        let devices = vec![descriptor("3-2"), descriptor("3-4")];
        let (mut session, _) = fake_session(devices.clone());
        let request = encode_request(&OpRequest::DeviceList).expect("a list encodes");
        let encoded = exchange(&mut session, request);
        assert_eq!(
            parse_reply(&encoded),
            Ok(OpReply::DeviceList(devices)),
            "descriptor fields and interface records changed"
        );
    }

    #[test]
    fn import_success_is_record_only_and_failure_is_not_empty_success() {
        let (mut session, state) = fake_session(vec![descriptor("3-2")]);
        let encoded = import(&mut session, "3-2");
        let mut record_only = descriptor("3-2");
        record_only.interfaces.clear();
        assert_eq!(
            parse_reply(&encoded),
            Ok(OpReply::Import(ImportReply::Success(record_only)))
        );
        assert_eq!(state.borrow().opened, ["3-2"]);

        let (mut missing, _) = fake_session(vec![descriptor("3-2")]);
        let encoded = import(&mut missing, "3-99");
        assert_eq!(encoded.len(), 8);
        assert_eq!(
            parse_reply(&encoded),
            Ok(OpReply::Import(ImportReply::Failure(IMPORT_FAILED)))
        );
        assert_eq!(missing.last_error(), Some("no device at 3-99"));
    }

    #[test]
    fn a_failed_import_keeps_coalesced_follow_up_operations_in_phase() {
        let devices = vec![descriptor("3-2")];
        let (mut session, state) = fake_session(devices.clone());
        let mut wire = encode_request(&OpRequest::Import {
            busid: "3-99".to_owned(),
        })
        .unwrap();
        wire.extend(encode_request(&OpRequest::DeviceList).unwrap());
        wire.extend(
            encode_request(&OpRequest::Import {
                busid: "3-2".to_owned(),
            })
            .unwrap(),
        );
        let encoded = exchange(&mut session, wire);
        let list_size = encode_reply(&OpReply::DeviceList(devices.clone()))
            .unwrap()
            .len();
        let success_at = 8 + list_size;
        assert_eq!(
            parse_reply(&encoded[..8]),
            Ok(OpReply::Import(ImportReply::Failure(IMPORT_FAILED)))
        );
        assert_eq!(
            parse_reply(&encoded[8..success_at]),
            Ok(OpReply::DeviceList(devices))
        );
        let mut record_only = descriptor("3-2");
        record_only.interfaces.clear();
        assert_eq!(
            parse_reply(&encoded[success_at..]),
            Ok(OpReply::Import(ImportReply::Success(record_only)))
        );
        assert_eq!(state.borrow().opened, ["3-99", "3-2"]);
    }

    #[test]
    fn enumeration_failure_does_not_become_an_empty_device_list() {
        let (mut session, state) = fake_session(Vec::new());
        state.borrow_mut().list_error = Some("host query failed".to_owned());
        let request = encode_request(&OpRequest::DeviceList).expect("a list encodes");
        assert_eq!(
            session.handle(TunnelBody::Data(request)),
            Err(SessionError::DeviceListFailed(
                "host query failed".to_owned()
            ))
        );
        assert_eq!(
            session.handle(TunnelBody::Data(
                encode_request(&OpRequest::DeviceList).unwrap()
            )),
            Err(SessionError::Closed)
        );
    }

    #[test]
    fn immediate_and_deferred_in_and_out_replies_keep_their_bounds() {
        let (mut session, state) = fake_session(vec![descriptor("3-2")]);
        import(&mut session, "3-2");
        state.borrow_mut().immediate.insert(
            1,
            PhysicalCompletion {
                status: 0,
                actual_length: 3,
                data: vec![1, 2, 3],
            },
        );
        let request = transfer(1, Direction::In, 4);
        let encoded = submit(&mut session, &request);
        assert_eq!(
            parse_ret_submit(&encoded, Direction::In, 4),
            Ok(RetSubmit {
                seqnum: 1,
                direction: Direction::In,
                transfer_buffer_length: 4,
                status: 0,
                actual_length: 3,
                data: vec![1, 2, 3],
            })
        );

        state.borrow_mut().immediate.insert(
            4,
            PhysicalCompletion {
                status: 0,
                actual_length: 2,
                data: Vec::new(),
            },
        );
        let immediate_out = transfer(4, Direction::Out, 2);
        let encoded = submit(&mut session, &immediate_out);
        let ret = parse_ret_submit(&encoded, Direction::Out, 2).unwrap();
        assert_eq!(ret.actual_length, 2);
        assert!(ret.data.is_empty());

        let out = transfer(2, Direction::Out, 3);
        assert!(submit(&mut session, &out).is_empty());
        let encoded = complete(
            &mut session,
            2,
            PhysicalCompletion {
                status: 0,
                actual_length: 3,
                data: Vec::new(),
            },
        )
        .unwrap();
        let ret = parse_ret_submit(&encoded, Direction::Out, 3).unwrap();
        assert_eq!(ret.actual_length, 3);
        assert!(ret.data.is_empty());

        let input = transfer(3, Direction::In, 5);
        assert!(submit(&mut session, &input).is_empty());
        let encoded = complete(
            &mut session,
            3,
            PhysicalCompletion {
                status: 0,
                actual_length: 2,
                data: vec![8, 9],
            },
        )
        .unwrap();
        assert_eq!(
            parse_ret_submit(&encoded, Direction::In, 5).unwrap().data,
            [8, 9]
        );
    }

    #[test]
    fn a_maximum_in_completion_chunks_and_reassembles_exactly() {
        let (mut session, state) = fake_session(vec![descriptor("3-2")]);
        import(&mut session, "3-2");
        let payload = vec![0xa5; 65536];
        state.borrow_mut().immediate.insert(
            90,
            PhysicalCompletion {
                status: 0,
                actual_length: 65536,
                data: payload.clone(),
            },
        );
        let bodies = session
            .handle(TunnelBody::Data(
                encode_cmd_submit(&transfer(90, Direction::In, 65536)).unwrap(),
            ))
            .unwrap();
        assert_eq!(bodies.len(), 5);
        assert!(bodies.iter().all(|body| match body {
            TunnelBody::Data(data) => !data.is_empty() && data.len() <= MAX_TUNNEL_DATA,
            _ => false,
        }));
        let encoded = join_bodies(bodies);
        assert_eq!(
            parse_ret_submit(&encoded, Direction::In, 65536),
            Ok(RetSubmit {
                seqnum: 90,
                direction: Direction::In,
                transfer_buffer_length: 65536,
                status: 0,
                actual_length: 65536,
                data: payload,
            })
        );
    }

    #[test]
    fn invalid_completions_are_fatal_without_accepting_corrections() {
        let cases = [
            (
                "actual length above the original bound",
                Direction::In,
                PhysicalCompletion {
                    status: 0,
                    actual_length: 5,
                    data: vec![1, 2, 3, 4, 5],
                },
            ),
            (
                "negative actual length",
                Direction::In,
                PhysicalCompletion {
                    status: 0,
                    actual_length: -1,
                    data: Vec::new(),
                },
            ),
            (
                "IN data length mismatch",
                Direction::In,
                PhysicalCompletion {
                    status: 0,
                    actual_length: 2,
                    data: vec![1],
                },
            ),
            (
                "OUT completion carrying data",
                Direction::Out,
                PhysicalCompletion {
                    status: 0,
                    actual_length: 4,
                    data: vec![1, 2, 3, 4],
                },
            ),
        ];
        for (name, direction, invalid) in cases {
            for immediate in [false, true] {
                let (mut session, state) = fake_session(vec![descriptor("3-2")]);
                import(&mut session, "3-2");
                let request = transfer(80, direction, 4);
                if immediate {
                    state.borrow_mut().immediate.insert(80, invalid.clone());
                    assert!(matches!(
                        session.handle(TunnelBody::Data(encode_cmd_submit(&request).unwrap())),
                        Err(SessionError::Codec(_))
                    ));
                } else {
                    assert!(submit(&mut session, &request).is_empty());
                    assert!(matches!(
                        complete(&mut session, 80, invalid.clone()),
                        Err(SessionError::Codec(_))
                    ));
                    assert!(session.pending.contains_key(&80), "{name}");
                }
                assert!(!session.recent_completions.contains(&80), "{name}");
                assert_eq!(
                    complete(
                        &mut session,
                        80,
                        PhysicalCompletion {
                            status: 0,
                            actual_length: 0,
                            data: Vec::new(),
                        },
                    ),
                    Err(SessionError::Closed),
                    "{name}: immediate={immediate}"
                );
                assert_eq!(
                    session.handle(TunnelBody::Data(
                        encode_cmd_submit(&transfer(81, Direction::In, 0)).unwrap()
                    )),
                    Err(SessionError::Closed),
                    "{name}: immediate={immediate}"
                );
                assert_eq!(session.close(), TunnelBody::Closed(ClosedOutcome::Released));
                assert_eq!(state.borrow().releases, 1);
            }
        }
    }

    #[test]
    fn real_error_statuses_and_zero_length_successes_are_preserved() {
        let (mut session, state) = fake_session(vec![descriptor("3-2")]);
        import(&mut session, "3-2");
        for (seqnum, status) in [(10, -5), (11, 0), (12, -32)] {
            state.borrow_mut().immediate.insert(
                seqnum,
                PhysicalCompletion {
                    status,
                    actual_length: 0,
                    data: Vec::new(),
                },
            );
            let request = transfer(seqnum, Direction::In, 4);
            let encoded = submit(&mut session, &request);
            let ret = parse_ret_submit(&encoded, Direction::In, 4).unwrap();
            assert_eq!(ret.status, status);
            assert_eq!(ret.actual_length, 0);
            assert!(ret.data.is_empty());
        }
    }

    #[test]
    fn duplicate_submission_sequences_are_protocol_errors() {
        let (mut session, state) = fake_session(vec![descriptor("3-2")]);
        import(&mut session, "3-2");
        let request = transfer(20, Direction::In, 4);
        assert!(submit(&mut session, &request).is_empty());
        let wire = encode_cmd_submit(&request).unwrap();
        assert_eq!(
            session.handle(TunnelBody::Data(wire)),
            Err(SessionError::DuplicateSubmission(20))
        );
        assert_eq!(state.borrow().submitted, [20]);
        assert_eq!(
            session.handle(TunnelBody::Data(
                encode_cmd_submit(&transfer(21, Direction::In, 0)).unwrap()
            )),
            Err(SessionError::Closed)
        );
    }

    #[test]
    fn recent_sequence_names_are_bounded_and_reusable_after_eviction() {
        let (mut session, state) = fake_session(vec![descriptor("3-2")]);
        import(&mut session, "3-2");
        let last = u32::try_from(RECENT_COMPLETIONS).unwrap();
        for seqnum in 0..=last {
            state.borrow_mut().immediate.insert(
                seqnum,
                PhysicalCompletion {
                    status: 0,
                    actual_length: 0,
                    data: Vec::new(),
                },
            );
            assert_eq!(
                submit(&mut session, &transfer(seqnum, Direction::In, 0)).len(),
                48
            );
        }
        assert_eq!(session.recent_completions.len(), RECENT_COMPLETIONS);
        assert!(!session.recent_completions.contains(&0));

        state.borrow_mut().immediate.insert(
            0,
            PhysicalCompletion {
                status: 0,
                actual_length: 0,
                data: Vec::new(),
            },
        );
        assert_eq!(
            submit(&mut session, &transfer(0, Direction::In, 0)).len(),
            48
        );
        assert_eq!(session.recent_completions.len(), RECENT_COMPLETIONS);
        assert!(session.recent_completions.contains(&0));
        assert!(!session.recent_completions.contains(&1));
        assert_eq!(
            session.handle(TunnelBody::Data(
                encode_cmd_submit(&transfer(0, Direction::In, 0)).unwrap()
            )),
            Err(SessionError::DuplicateSubmission(0))
        );
    }

    #[test]
    fn true_cancellation_suppresses_a_later_target_callback() {
        let (mut session, state) = fake_session(vec![descriptor("3-2")]);
        import(&mut session, "3-2");
        let request = transfer(30, Direction::In, 4);
        assert!(submit(&mut session, &request).is_empty());
        state.borrow_mut().cancel_results.insert(30, CANCELED);
        assert_eq!(unlink(&mut session, 300, 30).unwrap().status, CANCELED);
        assert_eq!(unlink(&mut session, 301, 30).unwrap().status, 0);
        assert!(
            complete(
                &mut session,
                30,
                PhysicalCompletion {
                    status: 0,
                    actual_length: 4,
                    data: vec![1, 2, 3, 4],
                },
            )
            .unwrap()
            .is_empty()
        );
        assert_eq!(
            complete(
                &mut session,
                30,
                PhysicalCompletion {
                    status: 0,
                    actual_length: 0,
                    data: Vec::new(),
                },
            ),
            Err(SessionError::UnknownCompletion(30))
        );
    }

    #[test]
    fn completed_races_never_invent_a_second_submit() {
        let (mut session, state) = fake_session(vec![descriptor("3-2")]);
        import(&mut session, "3-2");
        let first = transfer(40, Direction::In, 2);
        assert!(submit(&mut session, &first).is_empty());
        let completed = complete(
            &mut session,
            40,
            PhysicalCompletion {
                status: 0,
                actual_length: 2,
                data: vec![4, 5],
            },
        )
        .unwrap();
        assert_eq!(
            parse_ret_submit(&completed, Direction::In, 2)
                .unwrap()
                .seqnum,
            40
        );
        assert_eq!(unlink(&mut session, 400, 40).unwrap().status, 0);

        let second = transfer(41, Direction::In, 2);
        assert!(submit(&mut session, &second).is_empty());
        assert_eq!(unlink(&mut session, 410, 41), None);
        let completed = complete(
            &mut session,
            41,
            PhysicalCompletion {
                status: 0,
                actual_length: 2,
                data: vec![6, 7],
            },
        )
        .unwrap();
        let (submit, unlink) = completed.split_at(50);
        assert_eq!(
            parse_ret_submit(submit, Direction::In, 2).unwrap().data,
            [6, 7]
        );
        assert_eq!(
            parse_ret_unlink(unlink),
            Ok(RetUnlink {
                seqnum: 410,
                status: 0,
            })
        );
        assert_eq!(state.borrow().canceled, [41]);
    }

    #[test]
    fn non_cancel_errors_propagate_and_leave_completion_live() {
        let (mut session, state) = fake_session(vec![descriptor("3-2")]);
        import(&mut session, "3-2");
        let request = transfer(50, Direction::In, 4);
        assert!(submit(&mut session, &request).is_empty());
        state.borrow_mut().cancel_results.insert(50, -5);
        assert_eq!(unlink(&mut session, 500, 50), None);
        let encoded = complete(
            &mut session,
            50,
            PhysicalCompletion {
                status: -71,
                actual_length: 0,
                data: Vec::new(),
            },
        )
        .unwrap();
        let (submit, unlink) = encoded.split_at(48);
        assert_eq!(
            parse_ret_submit(submit, Direction::In, 4).unwrap().status,
            -71
        );
        assert_eq!(
            parse_ret_unlink(unlink),
            Ok(RetUnlink {
                seqnum: 500,
                status: -5,
            })
        );
    }

    #[test]
    fn deferred_unlinks_retain_their_request_order() {
        let (mut session, state) = fake_session(vec![descriptor("3-2")]);
        import(&mut session, "3-2");
        let request = transfer(51, Direction::In, 4);
        assert!(submit(&mut session, &request).is_empty());
        assert_eq!(unlink(&mut session, 510, 51), None);
        state.borrow_mut().cancel_results.insert(51, -5);
        assert_eq!(unlink(&mut session, 511, 51), None);
        let encoded = complete(
            &mut session,
            51,
            PhysicalCompletion {
                status: 0,
                actual_length: 1,
                data: vec![9],
            },
        )
        .unwrap();
        assert_eq!(
            parse_ret_submit(&encoded[..49], Direction::In, 4)
                .unwrap()
                .data,
            [9]
        );
        assert_eq!(
            parse_ret_unlink(&encoded[49..97]),
            Ok(RetUnlink {
                seqnum: 510,
                status: 0,
            })
        );
        assert_eq!(
            parse_ret_unlink(&encoded[97..]),
            Ok(RetUnlink {
                seqnum: 511,
                status: -5,
            })
        );
    }

    #[test]
    fn release_success_failure_and_no_device_are_distinct_and_one_shot() {
        let (mut released, state) = fake_session(vec![descriptor("3-2")]);
        import(&mut released, "3-2");
        assert_eq!(
            released.close(),
            TunnelBody::Closed(ClosedOutcome::Released)
        );
        assert_eq!(
            released.close(),
            TunnelBody::Closed(ClosedOutcome::Released)
        );
        assert_eq!(state.borrow().releases, 1);

        let (mut failed, state) = fake_session(vec![descriptor("3-2")]);
        import(&mut failed, "3-2");
        state.borrow_mut().release_error = Some("kernel rollback failed".to_owned());
        assert_eq!(
            failed.close(),
            TunnelBody::Closed(ClosedOutcome::ReleaseFailed)
        );
        assert_eq!(
            failed.close(),
            TunnelBody::Closed(ClosedOutcome::ReleaseFailed)
        );
        assert_eq!(state.borrow().releases, 1);
        assert_eq!(failed.last_error(), Some("kernel rollback failed"));

        let (mut absent, state) = fake_session(Vec::new());
        assert_eq!(absent.close(), TunnelBody::Closed(ClosedOutcome::NoDevice));
        assert_eq!(state.borrow().releases, 0);
    }

    #[test]
    fn unconfirmed_and_post_close_activity_are_not_fake_replies() {
        let (mut session, state) = fake_session(vec![descriptor("3-2")]);
        import(&mut session, "3-2");
        let request = transfer(60, Direction::In, 4);
        assert!(submit(&mut session, &request).is_empty());
        assert_eq!(
            session.close_unconfirmed(),
            TunnelBody::Closed(ClosedOutcome::Unconfirmed)
        );
        assert_eq!(state.borrow().releases, 0);
        assert_eq!(
            session.handle(TunnelBody::Data(encode_cmd_submit(&request).unwrap())),
            Err(SessionError::Closed)
        );
        assert_eq!(
            session.complete(PendingCompletion {
                seqnum: 60,
                completion: PhysicalCompletion {
                    status: 0,
                    actual_length: 0,
                    data: Vec::new(),
                },
            }),
            Err(SessionError::Closed)
        );
    }

    #[test]
    fn an_import_and_immediate_urb_share_one_data_chunk() {
        let (mut session, state) = fake_session(vec![descriptor("3-2")]);
        state.borrow_mut().immediate.insert(
            70,
            PhysicalCompletion {
                status: 0,
                actual_length: 0,
                data: Vec::new(),
            },
        );
        let mut wire = encode_request(&OpRequest::Import {
            busid: "3-2".to_owned(),
        })
        .unwrap();
        wire.extend(encode_cmd_submit(&transfer(70, Direction::In, 0)).unwrap());
        let encoded = exchange(&mut session, wire);
        let import_size = encoded.len() - 48;
        assert!(matches!(
            parse_reply(&encoded[..import_size]),
            Ok(OpReply::Import(ImportReply::Success(_)))
        ));
        assert_eq!(
            parse_ret_submit(&encoded[import_size..], Direction::In, 0)
                .unwrap()
                .seqnum,
            70
        );
    }
}
