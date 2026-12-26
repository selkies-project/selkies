/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The answering end of the server's peer connection: its negotiation, the receivers of the picture
//! and the sound, the senders of the microphone and the webcam, and the input channel, all stepped on
//! one task.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use futures_util::{sink, stream};
use selkies_rtc::dtls::{self, Certificate};
use selkies_rtc::ice::connection::IceParameters as RemoteIce;
use selkies_rtc::ice::lite::LiteTimings;
use selkies_rtc::ice::{Candidate, IceConfig, IceServer, IceState};
use selkies_rtc::rtp::codecs::Codec;
use selkies_rtc::rtp::params::ReceiveEncoding;
use selkies_rtc::rtp::transport::SinkError;
use selkies_rtc::rtp::{
    CodecParameters, EncodedFrame, HeaderExtensionParameters, HeaderExtensionsMap, Kind, NoHooks,
    PacedTransport, PacketSink, ReceiveParameters, ReceivedFrame, RtcpPacket, RtpPacket,
    RtpReceiver, RtpRouter, RtpSender, SendParameters, SenderHooks, SenderTransport, TwccReceiver,
    clock,
};
use selkies_rtc::sctp::{
    DataChannel, DtlsDatagrams, Message as Said, SctpEvent, SctpTransport, Side,
};
use selkies_rtc::sdp::codecs::MediaKind;
use selkies_rtc::sdp::offer::{LocalTransport, Session, Transceiver};
use selkies_rtc::sdp::{
    Direction, DtlsFingerprint, DtlsRole, IceCandidate, IceParameters, SdpType,
};
use selkies_rtc::transport::{
    Incoming as Packet, Transport, TransportConfig, TransportEvent, TransportIo,
};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio_websockets::{CloseCode, Message};

use super::awaited::{Awaited, Due};
use super::messages::{self, PAUSE, Pauses, picture, said, samples, sound, verbs};
use super::motion::{Motion, Say};
use super::signaling::{Signal, Signaling};
use crate::decode::{Abilities, StreamFormat};
use crate::link::{CameraWay, Incoming, Link, LinkError};
use crate::monitors::PRIMARY_DISPLAY_ID;
use crate::room::{self, Look, Room};
use crate::types::{ClientConfig, ClientCoreError, Result, VideoCodec};
use crate::ws::protocol::{
    LONGEST_CONTROL_TEXT, MAX_INFLATED_BYTES, OPCODE_GZIP, OPCODE_MIC, OPCODE_STILL, OPCODE_WEBCAM,
    WEBCAM_HEADER_LEN, codec_from_wire_nibble, inflate_gzip_payload,
};
use crate::ws::session::Ending;

/// The channels the server opens: for the session's messages, and for the pointer's motion, which
/// keeps no order.
const INPUT: &str = "input";
const POINTER: &str = "pointer";
/// How much may wait on the pointer's channel before motion goes out more rarely.
const BACKED_UP: usize = 16 * 1024;
/// How often the peer is looked after, and how long it may say nothing before it counts as silent.
/// Its reports come twice a second at the least.
const LOOK: Duration = Duration::from_millis(250);
/// How long the signaling socket may take to close.
const GOODBYE: Duration = Duration::from_millis(500);
const SILENT: Duration = Duration::from_secs(3);
/// How often reports go out.
const REPORT_S: f64 = 1.0;
/// The least the camera is taken to send in bits a second, for what is sent again of the last frames
/// after it went still.
const CAMERA_LEAST: f64 = 200_000.0;
/// The packets of the data channel's association that may wait.
const PACKETS: usize = 4096;
/// The candidates taken ahead of the offer.
const CANDIDATES: usize = 64;
/// The clock of the video's RTP.
const VIDEO_CLOCK: f64 = 90_000.0;

fn failed(what: impl std::fmt::Display) -> ClientCoreError {
    ClientCoreError::Transport(format!("WebRTC: {what}"))
}

/// The session's end of the link, held by the peer's task.
pub(super) struct Ends {
    pub inbox: mpsc::Sender<std::result::Result<Incoming, LinkError>>,
    pub outgoing: mpsc::Receiver<Message>,
    pub silence: watch::Sender<bool>,
    /// Told once the input channel is open.
    pub opened: Option<oneshot::Sender<()>>,
}

/// The link's ends as the session holds them.
pub(super) fn ends(
    outbox: mpsc::Sender<Message>,
    mut incoming: mpsc::Receiver<std::result::Result<Incoming, LinkError>>,
    silent: watch::Receiver<bool>,
) -> Link {
    let out = sink::unfold(outbox, |outbox, message| async move {
        outbox.send(message).await.map_err(|_| LinkError::Closed)?;
        Ok(outbox)
    });
    Link {
        out: Box::pin(out),
        incoming: Box::pin(stream::poll_fn(move |cx| incoming.poll_recv(cx))),
        // The server knows its frames from RTP's feedback and is told nothing of them here.
        tells_arrivals: false,
        camera: CameraWay::Told,
        silent: Some(silent),
        last: None,
    }
}

/// The streams of the bundle.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Track {
    Picture,
    Sound,
}

/// RTP and the association's packets on their way through DTLS and SRTP.
struct Wire(Arc<Transport>);

impl PacketSink for Wire {
    fn send_rtp(&mut self, packet: Bytes) -> std::result::Result<(), SinkError> {
        let packet = packet
            .try_into_mut()
            .unwrap_or_else(|p| BytesMut::from(&p[..]));
        let sent = self.0.send_rtp_owned(packet);
        sent.map(drop).map_err(|e| SinkError(e.to_string()))
    }

    fn send_rtcp(&mut self, compound: &[u8]) -> std::result::Result<(), SinkError> {
        let sent = self.0.send_rtcp(compound);
        sent.map(drop).map_err(|e| SinkError(e.to_string()))
    }

    fn send_data(&mut self, packet: &[u8]) -> std::result::Result<(), SinkError> {
        self.0
            .send_data(packet)
            .map_err(|e| SinkError(e.to_string()))
    }

    fn peer_heard_at(&self) -> f64 {
        clock::monotonic() - self.0.peer_heard_at().elapsed().as_secs_f64()
    }
}

struct Datagrams(Arc<Transport>);

impl DtlsDatagrams for Datagrams {
    fn send(&self, packet: &[u8]) {
        let _ = self.0.send_data(packet);
    }
}

fn codec_parameters(codec: &selkies_rtc::sdp::Codec) -> CodecParameters {
    let parameters = codec.parameters.iter();
    let feedback = codec.rtcp_feedback.iter();
    CodecParameters {
        mime_type: codec.mime_type.clone(),
        clock_rate: codec.clock_rate,
        channels: codec.channels.unwrap_or(0),
        payload_type: codec.payload_type,
        parameters: parameters
            .map(|(k, v)| (k.clone(), v.clone().unwrap_or_default()))
            .collect::<BTreeMap<_, _>>(),
        rtcp_feedback: feedback
            .map(|f| (f.kind.clone(), f.parameter.clone().unwrap_or_default()))
            .collect(),
    }
}

/// Leaves out the video codecs no decoder here shows, each with what repairs it, so that the server
/// answers with one that is shown. Where that is none all stay, and the picture says so itself.
/// Forward error correction goes too: nothing here repairs a packet with it, and a server that was
/// told otherwise spends part of the rate on it as soon as packets are lost.
fn keep_shown(codecs: &mut Vec<selkies_rtc::sdp::Codec>, ours: &Abilities) {
    codecs.retain(|codec| !codec.mime_type.eq_ignore_ascii_case("video/flexfec-03"));
    let hidden: Vec<String> = VideoCodec::VIDEO
        .into_iter()
        .filter(|codec| !ours.shows(StreamFormat::plain(*codec)))
        .map(|codec| format!("video/{}", codec.wire_name()))
        .collect();
    let gone: Vec<u8> = codecs
        .iter()
        .filter(|codec| {
            hidden
                .iter()
                .any(|h| h.eq_ignore_ascii_case(&codec.mime_type))
        })
        .map(|codec| codec.payload_type)
        .collect();
    let repairs = |codec: &selkies_rtc::sdp::Codec| {
        let of = codec.parameters.iter().find(|(key, _)| *key == "apt")?;
        of.1.as_ref()?.parse::<u8>().ok()
    };
    let is_media = |codec: &selkies_rtc::sdp::Codec| {
        let mime = codec.mime_type.to_ascii_lowercase();
        VideoCodec::VIDEO
            .into_iter()
            .any(|c| mime == format!("video/{}", c.wire_name()))
    };
    let left = |codec: &selkies_rtc::sdp::Codec| !gone.contains(&codec.payload_type);
    if codecs.iter().any(|codec| is_media(codec) && left(codec)) {
        codecs.retain(|codec| left(codec) && !repairs(codec).is_some_and(|of| gone.contains(&of)));
    }
}

fn header_extensions(transceiver: &Transceiver) -> Vec<HeaderExtensionParameters> {
    let extensions = transceiver.header_extensions.iter();
    extensions
        .map(|h| HeaderExtensionParameters::new(h.id as u8, &h.uri))
        .collect()
}

fn local_transport(transport: &Transport) -> Result<LocalTransport> {
    let ice = transport.ice_parameters();
    let candidates = transport.local_candidates();
    let candidates = candidates
        .iter()
        .map(|c| IceCandidate::from_sdp(&c.to_sdp()));
    let fingerprints = transport.dtls_parameters().fingerprints.into_iter();
    Ok(LocalTransport {
        ice: IceParameters {
            username_fragment: Some(ice.username_fragment),
            password: Some(ice.password),
            ice_lite: ice.ice_lite,
        },
        candidates: candidates
            .collect::<std::result::Result<_, _>>()
            .map_err(failed)?,
        candidates_complete: transport.candidates_complete(),
        fingerprints: fingerprints
            .map(|f| DtlsFingerprint {
                algorithm: f.algorithm,
                value: f.value,
            })
            .collect(),
    })
}

/// The channels of the surround sound an offer has, or two.
fn channels_offered(offer: &str) -> u8 {
    let name = " multiopus/48000/";
    let channels = offer.lines().find_map(|line| line.split_once(name));
    channels
        .and_then(|(_, channels)| channels.trim().parse().ok())
        .unwrap_or(2)
}

/// Tell ICE of a candidate of the server's, `None` for the end of them.
async fn add_candidate(transport: &Transport, candidate: Option<&str>) {
    let parsed = match candidate.map(Candidate::from_sdp) {
        None => None,
        Some(Ok(candidate)) => Some(candidate),
        Some(Err(e)) => {
            log::debug!("a candidate that is none: {e}");
            return;
        }
    };
    let _ = transport.add_remote_candidate(parsed).await;
}

/// Tells the session that the server needs a key frame of the camera, which it asks for over RTCP
/// here and in a word of its own on the other transports.
struct AsksCamera(mpsc::Sender<std::result::Result<Incoming, LinkError>>);

impl SenderHooks for AsksCamera {
    fn pli(&mut self) {
        let asked = Message::text("WEBCAM_KEYFRAME".to_owned());
        let _ = self.0.try_send(Ok(Incoming::Message(asked)));
    }
}

/// One received stream.
struct Receiving {
    track: Track,
    receiver: RtpReceiver,
}

pub(super) struct Peer {
    config: ClientConfig,
    /// The socket, and the task that opens it again while it is cut.
    signaling: Option<Signaling>,
    resuming: Option<JoinHandle<Option<Signaling>>>,
    transport: Arc<Transport>,
    io: TransportIo,
    ends: Ends,
    router: RtpRouter<Track>,
    receiving: Vec<Receiving>,
    twcc: TwccReceiver,
    paced: PacedTransport<Wire>,
    microphone: Option<RtpSender>,
    webcam: Option<RtpSender>,
    /// The microphone's time in samples at 48 kHz.
    spoken: u32,
    /// The packets of the association on their way to it, and their other end until it starts.
    packets: mpsc::Sender<Bytes>,
    unread: Option<mpsc::Receiver<Bytes>>,
    capabilities: Option<selkies_rtc::sctp::SctpCapabilities>,
    association: Option<SctpTransport>,
    events: Option<mpsc::UnboundedReceiver<SctpEvent>>,
    channel: Option<DataChannel>,
    /// What is said on the channel, in order, by a task of its own.
    says: Option<mpsc::UnboundedSender<Said>>,
    /// The same for the pointer's motion, and whether its channel is backed up.
    moves: Option<mpsc::UnboundedSender<Said>>,
    backed_up: Arc<AtomicBool>,
    motion: Motion,
    frames: u16,
    /// The bytes of the camera since its way was last looked at.
    filmed: usize,
    hears: bool,
    pauses: Pauses,
    awaited: Awaited,
}

impl Peer {
    /// Answer the offer that comes on `signaling`, and start ICE and DTLS.
    pub(super) async fn answer(
        config: &ClientConfig,
        mut signaling: Signaling,
        servers: Vec<IceServer>,
        ends: Ends,
    ) -> Result<Peer> {
        let mut trickled = Vec::new();
        let offer = loop {
            match signaling.next().await {
                Ok(Signal::Offer(offer)) => break offer,
                Ok(Signal::Candidate(candidate)) if trickled.len() < CANDIDATES => {
                    trickled.push(candidate);
                }
                Ok(Signal::Candidate(_)) => {}
                Ok(Signal::Error(e)) => return Err(failed(e)),
                Err(ending) => {
                    let why = ending
                        .for_good()
                        .unwrap_or_else(|| "signaling ended".to_owned());
                    return Err(failed(why));
                }
            }
        };
        let mut session = Session::new(false, channels_offered(&offer));
        let negotiated = session
            .set_remote_description(SdpType::Offer, &offer)
            .map_err(failed)?;
        for transceiver in &mut session.transceivers {
            if transceiver.kind == MediaKind::Video {
                keep_shown(&mut transceiver.codecs, Abilities::ours());
            }
            transceiver.direction = match transceiver.offer_direction {
                Some(Direction::SendOnly) => Direction::SendOnly,
                _ => Direction::RecvOnly,
            };
        }
        let certificate = Certificate::generate().map_err(failed)?;
        let ice = IceConfig {
            servers,
            controlling: negotiated.ice_controlling.unwrap_or(false),
            ..IceConfig::default()
        };
        let (transport, io) = Transport::new(TransportConfig {
            ice,
            certificate: Arc::new(certificate),
            lite_timings: LiteTimings::default(),
        })
        .await
        .map_err(failed)?;
        let answer = session
            .create_answer(&local_transport(&transport)?)
            .map_err(failed)?;
        session
            .set_local_description(SdpType::Answer, &answer)
            .map_err(failed)?;
        signaling.answer(&answer).await?;

        let remote = negotiated
            .ice
            .ok_or_else(|| failed("an offer without ICE"))?;
        let remote = RemoteIce {
            username_fragment: remote.username_fragment.unwrap_or_default(),
            password: remote.password.unwrap_or_default(),
            ice_lite: remote.ice_lite,
        };
        let fingerprints = negotiated.fingerprints.into_iter();
        let certificate = dtls::DtlsParameters {
            fingerprints: fingerprints
                .map(|f| dtls::Fingerprint {
                    algorithm: f.algorithm,
                    value: f.value,
                })
                .collect(),
            role: dtls::DtlsRole::Auto,
        };
        // An offer leaves the role open, and the answer says client.
        let role = match session.dtls_role() {
            DtlsRole::Server => dtls::DtlsRole::Server,
            DtlsRole::Client | DtlsRole::Auto => dtls::DtlsRole::Client,
        };
        transport
            .start(remote, certificate, role)
            .await
            .map_err(failed)?;
        let transport = Arc::new(transport);
        let now = clock::monotonic();
        let (packets, unread) = mpsc::channel(PACKETS);
        let mut peer = Peer {
            config: config.clone(),
            signaling: Some(signaling),
            resuming: None,
            io,
            ends,
            router: RtpRouter::new(),
            receiving: Vec::new(),
            twcc: TwccReceiver::new(),
            paced: PacedTransport::new(Wire(Arc::clone(&transport)), None, now),
            transport,
            microphone: None,
            webcam: None,
            spoken: 0,
            packets,
            unread: Some(unread),
            capabilities: session.sctp.as_ref().and_then(|s| s.remote_caps),
            association: None,
            events: None,
            channel: None,
            says: None,
            moves: None,
            backed_up: Arc::default(),
            motion: Motion::default(),
            frames: 0,
            filmed: 0,
            hears: config.display_id == PRIMARY_DISPLAY_ID,
            pauses: Pauses::default(),
            awaited: Awaited::default(),
        };
        peer.tracks(&session);
        for candidate in negotiated.candidates {
            add_candidate(&peer.transport, Some(&candidate.to_sdp())).await;
        }
        for candidate in trickled {
            add_candidate(&peer.transport, candidate.as_deref()).await;
        }
        if negotiated.candidates_complete {
            add_candidate(&peer.transport, None).await;
        }
        Ok(peer)
    }

    /// Set up the receivers and the senders of what was negotiated.
    fn tracks(&mut self, session: &Session) {
        for transceiver in &session.transceivers {
            let codecs: Vec<_> = transceiver.codecs.iter().map(codec_parameters).collect();
            if codecs.is_empty() {
                continue;
            }
            let video = transceiver.kind == MediaKind::Video;
            if transceiver.direction == Direction::SendOnly {
                let kind = if video { Kind::Video } else { Kind::Audio };
                let hooks: Box<dyn SenderHooks + Send> = if video {
                    Box::new(AsksCamera(self.ends.inbox.clone()))
                } else {
                    Box::new(NoHooks)
                };
                let mut sender = RtpSender::new(kind, hooks);
                sender.set_ssrcs(transceiver.ssrc, transceiver.rtx_ssrc, transceiver.fec_ssrc);
                let started = sender.start(&SendParameters {
                    codecs,
                    header_extensions: header_extensions(transceiver),
                    mux_id: transceiver.mid.clone(),
                    cname: Some(session.cname().to_owned()),
                });
                if started.is_ok() {
                    let slot = if video {
                        &mut self.webcam
                    } else {
                        &mut self.microphone
                    };
                    slot.get_or_insert(sender);
                }
                continue;
            }
            let (track, kind) = if video {
                (Track::Picture, "video")
            } else {
                (Track::Sound, "audio")
            };
            if self.receiving.iter().any(|r| r.track == track) {
                continue;
            }
            let encodings = transceiver.remote_encodings.iter();
            let parameters = ReceiveParameters {
                codecs,
                header_extensions: header_extensions(transceiver),
                encodings: encodings
                    .map(|e| ReceiveEncoding {
                        ssrc: e.ssrc,
                        rtx_ssrc: e.rtx_ssrc,
                    })
                    .collect(),
                mux_id: transceiver.mid.clone(),
            };
            let mut receiver = RtpReceiver::new(kind).prompt();
            receiver.start(&parameters);
            receiver.set_rtcp_ssrc(transceiver.ssrc);
            let encodings = parameters.encodings.iter();
            let ssrcs: Vec<u32> = encodings
                .flat_map(|e| std::iter::once(e.ssrc).chain(e.rtx_ssrc))
                .collect();
            let types: Vec<u8> = parameters.codecs.iter().map(|c| c.payload_type).collect();
            self.router.register_receiver(track, &ssrcs, &types);
            self.receiving.push(Receiving { track, receiver });
        }
    }

    pub(super) async fn run(mut self) {
        let ended = self.serve().await;
        let last = match ended {
            Ending::Closed { code, reason } => {
                let code = CloseCode::try_from(code)
                    .ok()
                    .filter(|code| !code.is_reserved());
                let end = reason
                    .char_indices()
                    .map(|(at, _)| at)
                    .take_while(|at| *at <= 120)
                    .last();
                let reason = if reason.len() <= 123 {
                    &reason[..]
                } else {
                    &reason[..end.unwrap_or(0)]
                };
                Some(Ok(Incoming::Message(Message::close(code, reason))))
            }
            Ending::Killed(_) | Ending::Broken => None,
        };
        if let Some(last) = last {
            let _ = self.ends.inbox.send(last).await;
        }
        if let Some(association) = &self.association {
            association.stop();
        }
        if let Some(resuming) = &self.resuming {
            resuming.abort();
        }
        self.transport.close().await;
        // Last, as it takes until the server closes its own side.
        if let Some(signaling) = &mut self.signaling {
            let _ = tokio::time::timeout(GOODBYE, signaling.close()).await;
        }
    }

    async fn serve(&mut self) -> Ending {
        let mut look = tokio::time::interval(LOOK);
        look.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut report_at = Instant::now();
        let mut looked_at = Instant::now();
        let mut room = Room::default();
        self.look_at_the_way(room::EVERY, &mut room);
        let mut drain_at: Option<f64> = None;
        loop {
            let drain =
                drain_at.map(|at| Duration::from_secs_f64((at - clock::monotonic()).max(0.0)));
            let moves = self.motion.due(self.backed_up.load(Ordering::Relaxed));
            let moves = moves.map(|due| due.saturating_duration_since(Instant::now()));
            tokio::select! {
                packet = self.io.incoming.recv() => match packet {
                    Some(packet) => self.packet(packet),
                    None => return Ending::Broken,
                },
                event = self.io.events.recv() => {
                    let Some(event) = event else { return Ending::Broken };
                    if !self.transport_event(event).await {
                        return Ending::Broken;
                    }
                }
                event = next_event(&mut self.events) => match event {
                    Some(event) => self.channel_event(event),
                    None => return Ending::Broken,
                },
                signal = next_signal(&mut self.signaling) => match signal {
                    Ok(Signal::Candidate(candidate)) => add_candidate(&self.transport, candidate.as_deref()).await,
                    // The server renegotiates by a new session; an error here is of the past one.
                    Ok(Signal::Offer(_)) => return Ending::Broken,
                    Ok(Signal::Error(e)) => log::debug!("signaling: {e}"),
                    Err(Ending::Broken) => {
                        // The picture goes on meanwhile.
                        let cut = self.signaling.take();
                        self.resuming = cut.map(|s| tokio::spawn(s.resume(self.config.clone())));
                    }
                    Err(ended) => return ended,
                },
                resumed = resumed(&mut self.resuming) => {
                    self.resuming = None;
                    let Some(signaling) = resumed else { return Ending::Broken };
                    self.signaling = Some(signaling);
                }
                message = self.ends.outgoing.recv() => {
                    let Some(message) = message else { return Ending::Broken };
                    if message.is_close() {
                        return Ending::Closed { code: 1000, reason: String::new() };
                    }
                    self.outgoing(message);
                    drain_at = self.paced.drain(clock::monotonic());
                }
                () = sleep(moves), if moves.is_some() => {
                    if let Some(said) = self.motion.flush(Instant::now()) {
                        self.point(said);
                    }
                }
                () = sleep(drain), if drain.is_some() => {
                    drain_at = self.paced.drain(clock::monotonic());
                }
                _ = look.tick() => {
                    let quiet = self.transport.peer_heard_at().elapsed() >= SILENT;
                    self.ends.silence.send_if_modified(|said| std::mem::replace(said, quiet) != quiet);
                    match self.awaited.look(Instant::now()) {
                        Due::Nothing => {}
                        Due::Ask => {
                            log::info!("no picture came; it is asked for again");
                            self.say("START_VIDEO".to_owned());
                        }
                        Due::Replace => {
                            log::warn!("no picture came over WebRTC; the session is opened again");
                            return Ending::Broken;
                        }
                    }
                    if report_at.elapsed().as_secs_f64() >= REPORT_S {
                        report_at = Instant::now();
                        self.report();
                    }
                    if looked_at.elapsed() >= room::EVERY {
                        self.look_at_the_way(looked_at.elapsed(), &mut room);
                        looked_at = Instant::now();
                    }
                }
            }
        }
    }

    /// Holds the camera to what its way has room for, and what is sent again of it to a part of what it
    /// sent in the `time` since the last look. Each packet is sent twice for every time the server
    /// misses it, and on a link narrower than the camera most of those are lost as well: without a
    /// bound they took seven times what the camera did, and all else on that way waited behind them.
    fn look_at_the_way(&mut self, time: Duration, room: &mut Room) {
        let filmed = std::mem::take(&mut self.filmed) as f64 * 8.0 / time.as_secs_f64();
        let window = self.paced.twcc_state().take_window(clock::monotonic());
        if let Some(webcam) = &mut self.webcam {
            let arrives = window.as_ref().map(|window| window.goodput_bps as f64);
            webcam.set_repair_budget(Some(filmed.max(CAMERA_LEAST)), arrives);
        }
        let Some(window) = window else {
            return;
        };
        let queue = window.queue_ms.unwrap_or(0.0);
        let bitrate = room.look(Look {
            time,
            sent: filmed,
            came: Some(window.goodput_bps as f64),
            queue: queue.max(window.queue_rising_ms.unwrap_or(0.0)),
            packets: u32::try_from(window.received + window.lost).unwrap_or(u32::MAX),
            lost: u32::try_from(window.lost).unwrap_or(u32::MAX),
        });
        if let Some(bitrate) = bitrate {
            log::debug!(
                "room for {bitrate} bits a second of the camera: {} sent, {} arrive, {} of {} lost, a queue of {queue:.0} ms",
                window.sent_bps,
                window.goodput_bps,
                window.lost,
                window.received + window.lost
            );
            self.hand(Message::text(format!("WEBCAM_BITRATE {bitrate}")));
        }
    }

    fn packet(&mut self, packet: Packet) {
        let now = clock::monotonic();
        match packet {
            // The association asks again for what did not fit.
            Packet::Data(data) => drop(self.packets.try_send(data.freeze())),
            Packet::Rtcp { data, .. } => {
                let Ok(packets) = RtcpPacket::parse(&data) else {
                    return;
                };
                for packet in &packets {
                    for sender in [&mut self.microphone, &mut self.webcam]
                        .into_iter()
                        .flatten()
                    {
                        sender.handle_rtcp(packet, &mut self.paced, now);
                    }
                    for track in self.router.route_rtcp(packet).receivers {
                        if let Some(r) = self.receiving.iter_mut().find(|r| r.track == track) {
                            r.receiver.handle_rtcp(packet, now);
                        }
                    }
                }
            }
            Packet::Rtp { data, arrived } => self.rtp(&data.freeze(), arrived, now),
        }
    }

    fn rtp(&mut self, data: &Bytes, arrived: Instant, now: f64) {
        // Routed by its source and payload type first, then read with its own section's extensions.
        let Ok(header) = RtpPacket::parse(data, &HeaderExtensionsMap::default()) else {
            return;
        };
        let Some(track) = self.router.route_rtp(&header) else {
            return;
        };
        let Some(r) = self.receiving.iter_mut().find(|r| r.track == track) else {
            return;
        };
        let Ok(packet) = RtpPacket::parse(data, r.receiver.header_extensions()) else {
            return;
        };
        let number = packet.sequence_number;
        let arrival_ms = ((now - arrived.elapsed().as_secs_f64()) * 1000.0) as i64;
        let frames = r
            .receiver
            .handle_rtp(packet, arrival_ms, now, &mut self.twcc);
        let feedback: Vec<_> = r.receiver.take_rtcp().collect();
        for compound in feedback {
            self.paced.send_rtcp(&compound, now);
        }
        for frame in &frames {
            self.frame(track, number, frame);
        }
    }

    /// Hands on a frame, which the packet of this `number` completed.
    fn frame(&mut self, track: Track, number: u16, frame: &ReceivedFrame) {
        let message = match track {
            Track::Sound if !self.hears => return,
            Track::Sound => {
                if self.pauses.before(number, frame) {
                    self.hand(Message::binary(&PAUSE[..]));
                }
                sound(frame)
            }
            Track::Picture => {
                self.awaited.done();
                self.frames = self.frames.wrapping_add(1);
                picture(frame, self.frames)
            }
        };
        let Some(message) = message else {
            return;
        };
        let handed = self
            .ends
            .inbox
            .try_send(Ok(Incoming::Message(Message::binary(message))));
        // The frames after one let go predict from it.
        if handed.is_err() && track == Track::Picture {
            self.keyframe();
        }
    }

    fn keyframe(&mut self) {
        let now = clock::monotonic();
        for r in self
            .receiving
            .iter_mut()
            .filter(|r| r.track == Track::Picture)
        {
            r.receiver.request_keyframe();
            let asked: Vec<_> = r.receiver.take_rtcp().collect();
            for compound in asked {
                self.paced.send_rtcp(&compound, now);
            }
        }
    }

    fn report(&mut self) {
        let now = clock::monotonic();
        for sender in [&mut self.microphone, &mut self.webcam]
            .into_iter()
            .flatten()
        {
            if sender.packet_count() > 0 {
                sender.send_report(&mut self.paced, now);
            }
        }
        let reports = self
            .receiving
            .iter_mut()
            .filter_map(|r| r.receiver.rtcp_report(now));
        for compound in reports.collect::<Vec<_>>() {
            self.paced.send_rtcp(&compound, now);
        }
    }

    /// Whether the connection goes on.
    async fn transport_event(&mut self, event: TransportEvent) -> bool {
        match event {
            TransportEvent::IceState(state) => {
                log::debug!("ICE {}", state.as_str());
                !matches!(state, IceState::Failed | IceState::Closed)
            }
            TransportEvent::DtlsState(state) => {
                log::debug!("DTLS {}", state.as_str());
                if state == dtls::DtlsState::Connected {
                    self.associate();
                }
                !matches!(state, dtls::DtlsState::Failed | dtls::DtlsState::Closed)
            }
            TransportEvent::SelectedPair { local, remote } => {
                let kinds = (local.kind.as_str(), remote.kind.as_str());
                log::info!(
                    "WebRTC rides {}, {} to {}",
                    local.transport.as_str(),
                    kinds.0,
                    kinds.1
                );
                true
            }
            TransportEvent::LocalCandidate(candidate) => {
                // A socket that is cut is opened again; the candidate is one of several.
                if let Some(signaling) = &mut self.signaling {
                    let _ = signaling.candidate(&candidate.to_sdp()).await;
                }
                true
            }
            TransportEvent::Closed => false,
        }
    }

    /// Start the association, which DTLS can carry from here on.
    fn associate(&mut self) {
        let Some(unread) = self.unread.take() else {
            return;
        };
        let side = if self.transport.ice_role() == "controlling" {
            Side::Client
        } else {
            Side::Server
        };
        let dtls_client = self.transport.dtls_client().unwrap_or(true);
        let datagrams = Arc::new(Datagrams(Arc::clone(&self.transport)));
        let (association, events) =
            SctpTransport::spawn(side, dtls_client, self.capabilities, datagrams, unread);
        self.association = Some(association);
        self.events = Some(events);
    }

    fn channel_event(&mut self, event: SctpEvent) {
        match event {
            SctpEvent::ChannelOpened(id, parameters) if parameters.label == INPUT => {
                let Some(association) = &self.association else {
                    return;
                };
                let channel = association.channel(id, &parameters);
                let (says, mut to_say) = mpsc::unbounded_channel();
                let speaker = channel.clone();
                tokio::spawn(async move {
                    while let Some(message) = to_say.recv().await {
                        if let Err(e) = speaker.send(message).await {
                            log::debug!("not said on the data channel: {e}");
                        }
                    }
                });
                self.channel = Some(channel);
                self.says = Some(says);
                // The size it streams at is a verb here, where the WebSocket's settings hold it.
                let (width, height) = (self.config.initial_width, self.config.initial_height);
                self.say(format!("r,{width}x{height}"));
                // The sound is the primary's, and this peer's own is a stream nobody would hear.
                if !self.hears {
                    self.say("STOP_AUDIO".to_owned());
                }
                if let Some(opened) = self.ends.opened.take() {
                    let _ = opened.send(());
                }
            }
            SctpEvent::ChannelOpened(id, parameters) if parameters.label == POINTER => {
                let Some(association) = &self.association else {
                    return;
                };
                let channel = association.channel(id, &parameters);
                let (moves, mut to_say) = mpsc::unbounded_channel();
                let backed_up = Arc::clone(&self.backed_up);
                tokio::spawn(async move {
                    while let Some(message) = to_say.recv().await {
                        if channel.send(message).await.is_err() {
                            break;
                        }
                        let waits = channel.buffered_amount().await;
                        backed_up.store(waits > BACKED_UP, Ordering::Relaxed);
                    }
                });
                self.moves = Some(moves);
            }
            SctpEvent::Message(id, message)
                if self.channel.as_ref().is_some_and(|c| c.id() == id) =>
            {
                self.heard(message);
            }
            _ => {}
        }
    }

    fn say(&self, text: String) {
        if let Some(says) = &self.says {
            let _ = says.send(Said::Text(text));
        }
    }

    /// Says a verb of the application's, the pointer's motion on the channel of its own.
    fn point(&self, said: Say) {
        match said {
            Say::InOrder(text) => self.say(text),
            Say::Motion(text) => {
                let Some(moves) = &self.moves else {
                    self.say(text);
                    return;
                };
                if let Err(unsent) = moves.send(Said::Text(text))
                    && let Said::Text(text) = unsent.0
                {
                    self.say(text);
                }
            }
        }
    }

    /// Take a message of the server's off the channel.
    fn heard(&mut self, message: Said) {
        let text = match message {
            Said::Text(text) => text,
            Said::Binary(data) if data.first() == Some(&OPCODE_STILL) => {
                self.hand(Message::binary(data));
                return;
            }
            Said::Binary(data) if data.starts_with(&[0x1f, 0x8b]) => {
                match inflate_gzip_payload(&data, MAX_INFLATED_BYTES) {
                    Ok(text) => text,
                    Err(e) => {
                        log::debug!("a message of the data channel is not read: {e}");
                        return;
                    }
                }
            }
            Said::Binary(_) => return,
        };
        if text.starts_with('_') {
            self.hand(Message::text(text));
            return;
        }
        if text.starts_with("{\"type\":\"ping\"") || text.contains("\"type\":\"ping\"") {
            let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
            self.say(format!("pong,{}", since.unwrap_or_default().as_secs_f64()));
            return;
        }
        // A part of a copy is as long, with its frame around it.
        if text.len() > 2 * LONGEST_CONTROL_TEXT {
            log::warn!(
                "a message of {} bytes on the data channel is not read",
                text.len()
            );
            return;
        }
        if let Some(away) = messages::machine_away(&text) {
            self.awaited.away(away, Instant::now());
        }
        if text.contains("video_declined,") {
            self.awaited.decline();
        }
        for verb in verbs(&text) {
            self.hand(Message::text(verb));
        }
    }

    /// Hand the session a message that must not be lost; past a full queue it is, with a word.
    fn hand(&self, message: Message) {
        if self
            .ends
            .inbox
            .try_send(Ok(Incoming::Message(message)))
            .is_err()
        {
            log::warn!("the session does not take its messages; one is let go");
        }
    }

    fn outgoing(&mut self, message: Message) {
        if let Some(text) = message.as_text() {
            match said(text.to_owned()) {
                messages::Said::Keyframe => self.keyframe(),
                messages::Said::Verb(verb) => {
                    match verb.as_str() {
                        "STOP_AUDIO" => self.hears = false,
                        "START_AUDIO" => self.hears = true,
                        "START_VIDEO" => self.awaited.ask(Instant::now()),
                        "STOP_VIDEO" => self.awaited.done(),
                        _ => {}
                    }
                    let backed_up = self.backed_up.load(Ordering::Relaxed);
                    for said in self.motion.take(verb, Instant::now(), backed_up) {
                        self.point(said);
                    }
                }
                messages::Said::Nothing => {}
            }
            return;
        }
        let data = Bytes::from(message.into_payload());
        match data.first() {
            Some(&OPCODE_GZIP) => {
                if let Some(says) = &self.says {
                    let _ = says.send(Said::Binary(data.slice(1..)));
                }
            }
            Some(&OPCODE_MIC) => self.microphone(data.slice(1..)),
            Some(&OPCODE_WEBCAM) if data.len() > WEBCAM_HEADER_LEN => self.webcam(&data),
            _ => {}
        }
    }

    fn microphone(&mut self, opus: Bytes) {
        let (Some(sender), Some(samples)) = (self.microphone.as_mut(), samples(&opus)) else {
            return;
        };
        let frame = EncodedFrame {
            data: opus,
            timestamp: self.spoken,
            keyframe: true,
            ..EncodedFrame::default()
        };
        self.spoken = self.spoken.wrapping_add(samples);
        sender.push_frame(frame, &mut self.paced, clock::monotonic());
    }

    fn webcam(&mut self, message: &Bytes) {
        let (Some(sender), Some(codec)) =
            (self.webcam.as_mut(), codec_from_wire_nibble(message[1]))
        else {
            return;
        };
        let (mime, codec) = match codec {
            VideoCodec::H264 => ("video/H264", Codec::H264),
            VideoCodec::H265 => ("video/H265", Codec::H265),
            VideoCodec::Vp8 => ("video/VP8", Codec::Vp8),
            VideoCodec::Vp9 => ("video/VP9", Codec::Vp9),
            VideoCodec::Av1 => ("video/AV1", Codec::Av1),
            VideoCodec::Jpeg => return,
        };
        let same = sender.negotiated_codec(mime).is_some() && sender.switch_codec(mime);
        if !same && sender.negotiated_codec(mime).is_none() {
            return;
        }
        let now = clock::monotonic();
        let frame = EncodedFrame {
            // A copy, since the packets kept for a repair would hold on to the message, whose end
            // says that the frame is out.
            data: Bytes::copy_from_slice(&message[WEBCAM_HEADER_LEN..]),
            timestamp: (now * VIDEO_CLOCK) as u64 as u32,
            keyframe: message[2] & 1 != 0,
            codec: Some(codec),
            ..EncodedFrame::default()
        };
        self.filmed += frame.data.len();
        sender.push_frame(frame, &mut self.paced, now);
    }
}

async fn sleep(wait: Option<Duration>) {
    tokio::time::sleep(wait.unwrap_or_default()).await;
}

/// The next signal, for ever while the socket is cut.
async fn next_signal(signaling: &mut Option<Signaling>) -> std::result::Result<Signal, Ending> {
    match signaling {
        Some(signaling) => signaling.next().await,
        None => std::future::pending().await,
    }
}

async fn resumed(resuming: &mut Option<JoinHandle<Option<Signaling>>>) -> Option<Signaling> {
    match resuming {
        Some(task) => task.await.ok().flatten(),
        None => std::future::pending().await,
    }
}

async fn next_event(events: &mut Option<mpsc::UnboundedReceiver<SctpEvent>>) -> Option<SctpEvent> {
    match events {
        Some(events) => events.recv().await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::Shown;

    #[test]
    fn surround_sound_is_taken_where_it_is_offered() {
        let offer = "a=rtpmap:109 multiopus/48000/6\r\na=rtpmap:111 opus/48000/2\r\n";
        assert_eq!(channels_offered(offer), 6);
        assert_eq!(channels_offered("a=rtpmap:111 opus/48000/2"), 2);
    }

    #[test]
    fn an_answer_takes_the_codecs_that_are_shown() {
        let codec = |mime: &str, payload_type: u8, apt: Option<&str>| {
            let parameters = apt.map(|apt| ("apt".to_owned(), Some(apt.to_owned())));
            selkies_rtc::sdp::Codec {
                mime_type: mime.to_owned(),
                clock_rate: 90_000,
                channels: None,
                payload_type,
                parameters: parameters.into_iter().collect(),
                rtcp_feedback: Vec::new(),
            }
        };
        let offer = vec![
            codec("video/AV1", 96, None),
            codec("video/rtx", 97, Some("96")),
            codec("video/H264", 98, None),
            codec("video/rtx", 99, Some("98")),
            codec("video/flexfec-03", 100, None),
        ];
        let left = |shown: &[VideoCodec]| {
            let shown = shown.iter().map(|codec| Shown {
                format: StreamFormat::plain(*codec),
                by: String::new(),
                hardware: false,
                first: Duration::ZERO,
            });
            let ours = Abilities {
                shown: shown.collect(),
                ..Abilities::default()
            };
            let mut codecs = offer.clone();
            keep_shown(&mut codecs, &ours);
            codecs.iter().map(|c| c.payload_type).collect::<Vec<_>>()
        };
        assert_eq!(left(&[VideoCodec::H264]), [98, 99]);
        assert_eq!(left(&[VideoCodec::H264, VideoCodec::Av1]).len(), 4);
        assert_eq!(left(&[]).len(), 4, "an answer names some codec");
    }
}
