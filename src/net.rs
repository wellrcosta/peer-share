//! Peer connections: one UDP socket shared by all peers, one str0m `Rtc` per remote peer (full mesh).
//! Signaling (presence, offers, answers) goes through `signaling`; media goes peer to peer.

use std::collections::HashMap;
use std::hash::{BuildHasher, RandomState};
use std::io::ErrorKind;
use std::net::{IpAddr, SocketAddr, UdpSocket as StdUdpSocket};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Sender, SyncSender, TrySendError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use str0m::change::{SdpAnswer, SdpOffer, SdpPendingOffer};
use str0m::format::Codec;
use str0m::media::{Direction, Frequency, KeyframeRequestKind, MediaData, MediaKind, MediaTime, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc, RtcConfig};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;

use crate::audio::AudioMsg;
use crate::receiver::ReceiverMsg;
use crate::room::{LinkStats, NetworkStatus, PeerView, Reach, Shared};
use crate::signaling::{Envelope, PeerId, Signal, SignalEvent, Signaling};
use crate::stun::Stun;

/// A connection still not up after this long is offered again.
const OFFER_RETRY_AFTER: Duration = Duration::from_secs(8);
const KEYFRAME_REQUEST_INTERVAL: Duration = Duration::from_secs(1);
const STUN_TIMEOUT: Duration = Duration::from_secs(2);
/// Home routers and carrier NATs forget idle UDP mappings after ~30 s.
const STUN_REFRESH_INTERVAL: Duration = Duration::from_secs(15);
const MAX_DATAGRAM: usize = 2000;
/// How often str0m reports RTT, jitter and loss for the UI.
const STATS_INTERVAL: Duration = Duration::from_secs(1);
/// RTP clock of H.264 video, to turn jitter into milliseconds.
const VIDEO_CLOCK_KHZ: f32 = 90.0;

pub enum NetCommand {
    /// One encoded H.264 frame, sent as-is to every connected peer.
    Video(Arc<[u8]>),
    /// One Opus packet of local computer sound.
    Audio(Arc<[u8]>),
    SetSharing(bool),
    Leave,
}

#[derive(Clone)]
pub struct NetHandle {
    commands: mpsc::UnboundedSender<NetCommand>,
}

impl NetHandle {
    pub fn send(&self, command: NetCommand) {
        let _ = self.commands.send(command);
    }
}

pub fn start(
    room: String,
    password: String,
    nick: String,
    shared: Arc<Shared>,
    video_out: SyncSender<ReceiverMsg>,
    audio_out: Sender<AudioMsg>,
) -> NetHandle {
    let (commands_tx, commands_rx) = mpsc::unbounded_channel();
    thread::Builder::new()
        .name("net".into())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("failed to build network runtime");
            if let Err(error) = runtime.block_on(run(room, password, nick, &shared, video_out, audio_out, commands_rx)) {
                shared.update(|view| view.status = format!("Network error: {error:#}"));
            }
        })
        .expect("failed to spawn network thread");
    NetHandle { commands: commands_tx }
}

async fn run(
    room: String,
    password: String,
    nick: String,
    shared: &Shared,
    video_out: SyncSender<ReceiverMsg>,
    audio_out: Sender<AudioMsg>,
    mut commands: mpsc::UnboundedReceiver<NetCommand>,
) -> Result<()> {
    let my_id = random_peer_id();
    let sockets = open_sockets().await?;
    let (signaling, mut signals) = Signaling::join(&room, &password, my_id.clone()).await?;
    shared.update(|view| {
        view.status = "Waiting for others to join…".into();
        view.network = Some(sockets.network);
    });

    let mut net = Net {
        my_id,
        nick,
        sharing: false,
        socket: sockets.v4.clone(),
        local_addr: sockets.v4_local,
        socket6: sockets.v6.clone(),
        public_addr: sockets.public_addr,
        stun: sockets.stun,
        started: Instant::now(),
        peers: HashMap::new(),
        signaling,
        shared,
        video_out,
        audio_out,
    };
    net.announce();

    let (socket, socket6) = (sockets.v4, sockets.v6);
    let mut buf = vec![0u8; MAX_DATAGRAM];
    let mut buf6 = vec![0u8; MAX_DATAGRAM];
    let mut next_retry = Instant::now() + OFFER_RETRY_AFTER;
    let mut next_stun = Instant::now() + STUN_REFRESH_INTERVAL;
    loop {
        let deadline = net.drive().min(next_retry).min(next_stun);
        tokio::select! {
            received = socket.recv_from(&mut buf) => match received {
                Ok((len, source)) => net.handle_packet(&buf[..len], source),
                // Windows reports an earlier send to a closed port here; the socket still works.
                Err(error) if error.kind() == ErrorKind::ConnectionReset => {}
                Err(error) => return Err(error).context("receiving from UDP socket"),
            },
            received = recv_if_open(socket6.as_deref(), &mut buf6) => {
                // IPv6 is a bonus path: a failing socket must not take the room down.
                if let Ok((len, source)) = received {
                    net.handle_packet(&buf6[..len], source);
                }
            }
            Some(event) = signals.recv() => match event {
                SignalEvent::Message(envelope) => net.handle_signal(envelope),
                SignalEvent::Rejoined { peers } => net.on_rejoined(&peers),
            },
            command = commands.recv() => match command {
                Some(NetCommand::Video(packet)) => net.send_video(packet),
                Some(NetCommand::Audio(packet)) => net.send_audio(packet),
                Some(NetCommand::SetSharing(sharing)) => {
                    net.set_sharing(sharing);
                }
                Some(NetCommand::Leave) | None => break,
            },
            () = tokio::time::sleep_until(deadline.into()) => {
                let now = Instant::now();
                net.handle_timeout(now);
                if now >= next_stun {
                    net.stun.send(&net.socket);
                    next_stun = now + STUN_REFRESH_INTERVAL;
                }
                if now >= next_retry {
                    net.retry_offers();
                    next_retry = now + OFFER_RETRY_AFTER;
                }
            }
        }
    }

    // Closing our connection is how the server tells the room we left.
    net.signaling.shutdown().await;
    Ok(())
}

struct Sockets {
    v4: Arc<UdpSocket>,
    v4_local: SocketAddr,
    /// Present when this computer has a routable IPv6 address: no NAT there, so it often
    /// connects peers that IPv4 hole punching cannot.
    v6: Option<Arc<UdpSocket>>,
    public_addr: Option<SocketAddr>,
    stun: Stun,
    /// How reachable we are, shown in the UI to help debug failed connections.
    network: NetworkStatus,
}

/// Binds the shared UDP sockets and learns our public IPv4 address via STUN.
async fn open_sockets() -> Result<Sockets> {
    let socket = UdpSocket::bind("0.0.0.0:0").await.context("binding UDP socket")?;
    let lan_ip = primary_ip("1.1.1.1:80").context("no network connection")?;
    let v4_local = SocketAddr::new(lan_ip, socket.local_addr()?.port());

    let stun = Stun::resolve().await;
    let answers = stun.discover(&socket, STUN_TIMEOUT).await;
    let public_addr = answers.first().copied();
    let (ipv4, ipv4_detail) = match public_addr {
        None => (Reach::LanOnly, "no STUN reply (LAN only)"),
        Some(_) if answers.iter().any(|addr| Some(*addr) != public_addr) => (Reach::Limited, "strict NAT"),
        Some(public) if public == v4_local => (Reach::Good, "public address"),
        Some(_) => (Reach::Good, "NAT ok"),
    };

    let v6 = open_ipv6_socket().await.map(Arc::new);
    let network = NetworkStatus {
        ipv4,
        ipv4_detail,
        ipv6: v6.is_some(),
    };
    Ok(Sockets {
        v4: Arc::new(socket),
        v4_local,
        v6,
        public_addr,
        stun,
        network,
    })
}

async fn open_ipv6_socket() -> Option<UdpSocket> {
    let ip = primary_ip("[2606:4700:4700::1111]:80")?;
    UdpSocket::bind(SocketAddr::new(ip, 0)).await.ok()
}

/// Waits forever when the socket does not exist, so it can sit in a `select!`.
async fn recv_if_open(socket: Option<&UdpSocket>, buf: &mut [u8]) -> std::io::Result<(usize, SocketAddr)> {
    match socket {
        Some(socket) => socket.recv_from(buf).await,
        None => std::future::pending().await,
    }
}

/// Connecting a UDP socket sends nothing; it only makes the OS pick the outgoing interface.
fn primary_ip(internet_host: &str) -> Option<IpAddr> {
    let any: SocketAddr = if internet_host.starts_with('[') { "[::]:0" } else { "0.0.0.0:0" }.parse().ok()?;
    let probe = StdUdpSocket::bind(any).ok()?;
    probe.connect(internet_host).ok()?;
    Some(probe.local_addr().ok()?.ip())
}

fn random_peer_id() -> PeerId {
    format!("{:016x}", RandomState::new().hash_one(Instant::now()))
}

struct Peer {
    rtc: Rtc,
    video_mid: Option<Mid>,
    audio_mid: Option<Mid>,
    pending_offer: Option<SdpPendingOffer>,
    created_at: Instant,
    connected: bool,
    closed: bool,
    last_keyframe_request: Option<Instant>,
    /// The decoder fell behind and video was dropped: skip frames until a keyframe.
    awaiting_keyframe: bool,
    /// Share of our video packets this viewer reports lost, 0.0..=1.0.
    video_loss: Option<f32>,
    last_video_report: Option<str0m::rtp::SeqNo>,
    receiving_video: bool,
}

impl Peer {
    fn new(rtc: Rtc, video_mid: Option<Mid>, audio_mid: Option<Mid>, pending_offer: Option<SdpPendingOffer>) -> Self {
        Self {
            rtc,
            video_mid,
            audio_mid,
            pending_offer,
            created_at: Instant::now(),
            connected: false,
            closed: false,
            last_keyframe_request: None,
            awaiting_keyframe: false,
            video_loss: None,
            last_video_report: None,
            receiving_video: false,
        }
    }
}

struct Net<'a> {
    my_id: PeerId,
    nick: String,
    sharing: bool,
    socket: Arc<UdpSocket>,
    local_addr: SocketAddr,
    socket6: Option<Arc<UdpSocket>>,
    public_addr: Option<SocketAddr>,
    stun: Stun,
    started: Instant,
    peers: HashMap<PeerId, Peer>,
    signaling: Signaling,
    shared: &'a Shared,
    video_out: SyncSender<ReceiverMsg>,
    audio_out: Sender<AudioMsg>,
}

impl Net<'_> {
    fn announce(&self) {
        let hello = Signal::Hello {
            nick: self.nick.clone(),
            sharing: self.sharing,
        };
        self.signaling.send(None, hello);
    }

    // --- Signaling -----------------------------------------------------------

    fn handle_signal(&mut self, envelope: Envelope) {
        let from = envelope.from;
        match envelope.signal {
            Signal::Hello { nick, sharing } => self.on_hello(&from, nick, sharing),
            Signal::Bye => self.remove_peer(&from),
            Signal::Offer { sdp } => self.on_offer(&from, &sdp),
            Signal::Answer { sdp } => self.on_answer(&from, &sdp),
        }
    }

    fn on_hello(&mut self, from: &PeerId, nick: String, sharing: bool) {
        let (is_new, stopped_sharing) = self.shared.update(|view| {
            let is_new = !view.peers.contains_key(from);
            let peer = view.peers.entry(from.clone()).or_insert_with(new_peer_view);
            let stopped_sharing = peer.sharing && !sharing;
            peer.nick = nick;
            peer.sharing = sharing;
            if !sharing {
                peer.frame = None;
            }
            (is_new, stopped_sharing)
        });
        if is_new {
            self.announce(); // let the newcomer see us without waiting for the next tick
        }
        if stopped_sharing {
            let _ = self.video_out.send(ReceiverMsg::Gone(from.clone()));
        }
        // The lower id always offers, so two peers never offer to each other at once.
        if self.my_id < *from && self.needs_offer(from) {
            self.send_offer(from);
        }
    }

    fn needs_offer(&self, peer: &PeerId) -> bool {
        match self.peers.get(peer) {
            None => true,
            Some(peer) => !peer.connected && peer.created_at.elapsed() > OFFER_RETRY_AFTER,
        }
    }

    fn send_offer(&mut self, to: &PeerId) {
        let mut rtc = self.new_rtc();
        let mut change = rtc.sdp_api();
        let video = change.add_media(MediaKind::Video, Direction::SendRecv, None, None, None);
        let audio = change.add_media(MediaKind::Audio, Direction::SendRecv, None, None, None);
        let Some((offer, pending)) = change.apply() else { return };
        self.peers.insert(to.clone(), Peer::new(rtc, Some(video), Some(audio), Some(pending)));
        self.signaling.send(Some(to), Signal::Offer { sdp: offer.to_sdp_string() });
    }

    fn on_offer(&mut self, from: &PeerId, sdp: &str) {
        let Ok(offer) = SdpOffer::from_sdp_string(sdp) else { return };
        let mut rtc = self.new_rtc();
        let Ok(answer) = rtc.sdp_api().accept_offer(offer) else { return };
        // Replaces any stale connection: the offerer only re-offers when ours failed.
        self.peers.insert(from.clone(), Peer::new(rtc, None, None, None));
        self.shared.update(|view| {
            view.peers.entry(from.clone()).or_insert_with(new_peer_view);
        });
        self.signaling.send(Some(from), Signal::Answer { sdp: answer.to_sdp_string() });
    }

    fn on_answer(&mut self, from: &PeerId, sdp: &str) {
        let Some(peer) = self.peers.get_mut(from) else { return };
        let Some(pending) = peer.pending_offer.take() else { return };
        let Ok(answer) = SdpAnswer::from_sdp_string(sdp) else { return };
        if let Err(error) = peer.rtc.sdp_api().accept_answer(pending, answer) {
            eprintln!("[net] bad answer from {from}: {error}");
            peer.closed = true;
        }
    }

    fn new_rtc(&self) -> Rtc {
        let mut rtc = RtcConfig::new()
            .clear_codecs()
            .enable_h264(true)
            .enable_opus(true, false)
            .set_stats_interval(Some(STATS_INTERVAL))
            .build(Instant::now());
        for candidate in self.local_candidates() {
            rtc.add_local_candidate(candidate);
        }
        rtc
    }

    fn local_candidates(&self) -> Vec<Candidate> {
        let mut candidates: Vec<Candidate> = Candidate::host(self.local_addr, "udp").ok().into_iter().collect();
        if let Some(local6) = self.socket6.as_ref().and_then(|socket| socket.local_addr().ok()) {
            candidates.extend(Candidate::host(local6, "udp").ok());
        }
        if let Some(public) = self.public_addr.filter(|public| *public != self.local_addr) {
            candidates.extend(Candidate::server_reflexive(public, self.local_addr, "udp").ok());
        }
        candidates
    }

    /// Back on the server after losing it: drop whoever left meanwhile and say hello again,
    /// since the others may have dropped us.
    fn on_rejoined(&mut self, present: &[PeerId]) {
        let known: Vec<PeerId> = self.shared.view.lock().unwrap().peers.keys().cloned().collect();
        for id in known.iter().filter(|id| !present.contains(id)) {
            self.remove_peer(id);
        }
        self.announce();
    }

    /// Offers again to peers whose connection never came up; only the lower id offers.
    fn retry_offers(&mut self) {
        let known: Vec<PeerId> = self.shared.view.lock().unwrap().peers.keys().cloned().collect();
        for id in known {
            if self.my_id < id && self.needs_offer(&id) {
                self.send_offer(&id);
            }
        }
    }

    fn remove_peer(&mut self, id: &PeerId) {
        self.peers.remove(id);
        self.report_viewers();
        self.shared.update(|view| view.peers.remove(id));
        let _ = self.video_out.send(ReceiverMsg::Gone(id.clone()));
        let _ = self.audio_out.send(AudioMsg::Gone(id.clone()));
    }

    // --- Media / transport ------------------------------------------------------

    /// Flushes every connection's pending output and handles its events.
    /// Returns when the next timer is due.
    fn drive(&mut self) -> Instant {
        loop {
            let (deadline, events) = self.poll_all();
            if events.is_empty() {
                self.drop_closed_peers();
                return deadline;
            }
            for (peer, event) in events {
                self.handle_event(&peer, event);
            }
        }
    }

    fn poll_all(&mut self) -> (Instant, Vec<(PeerId, Event)>) {
        let mut deadline = Instant::now() + Duration::from_secs(1);
        let mut events = Vec::new();
        for (id, peer) in &mut self.peers {
            loop {
                match peer.rtc.poll_output() {
                    Ok(Output::Timeout(at)) => {
                        deadline = deadline.min(at);
                        break;
                    }
                    Ok(Output::Transmit(transmit)) => {
                        // UDP sends practically never block; a full buffer just drops like the network would.
                        let socket = match &self.socket6 {
                            Some(socket6) if transmit.destination.is_ipv6() => socket6,
                            _ => &self.socket,
                        };
                        let _ = socket.try_send_to(&transmit.contents, transmit.destination);
                    }
                    Ok(Output::Event(event)) => events.push((id.clone(), event)),
                    Err(error) => {
                        eprintln!("[net] connection to {id} failed: {error}");
                        peer.closed = true;
                        break;
                    }
                }
            }
        }
        (deadline, events)
    }

    fn handle_event(&mut self, id: &PeerId, event: Event) {
        let Some(peer) = self.peers.get_mut(id) else { return };
        match event {
            Event::Connected => {
                peer.connected = true;
                self.shared.update(|view| {
                    if let Some(peer_view) = view.peers.get_mut(id) {
                        peer_view.connected = true;
                    }
                    view.status.clear();
                });
                if self.sharing {
                    self.shared.keyframe_wanted.store(true, Ordering::Relaxed);
                }
            }
            Event::IceConnectionStateChange(IceConnectionState::Disconnected) => peer.closed = true,
            Event::MediaAdded(media) if media.kind == MediaKind::Video => peer.video_mid = Some(media.mid),
            Event::MediaAdded(media) if media.kind == MediaKind::Audio => peer.audio_mid = Some(media.mid),
            Event::MediaData(data) if Some(data.mid) == peer.video_mid => {
                if !data.contiguous {
                    request_keyframe(peer); // lost packets: decoder needs a fresh start
                }
                forward_video(peer, id, data, &self.video_out);
            }
            Event::MediaData(data) if Some(data.mid) == peer.audio_mid => {
                let _ = self.audio_out.send(AudioMsg::Packet(id.clone(), data.data));
            }
            Event::KeyframeRequest(_) => self.shared.keyframe_wanted.store(true, Ordering::Relaxed),
            Event::PeerStats(stats) => {
                let pair = stats.selected_candidate_pair.as_ref();
                self.update_link(id, |link| {
                    link.rtt = pair.and_then(|pair| pair.current_round_trip_time).or(stats.rtt).or(link.rtt);
                    link.loss = stats.ingress_loss_fraction.or(link.loss);
                    link.ipv6 = pair.map(|pair| pair.local.addr.is_ipv6());
                });
            }
            Event::MediaIngressStats(stats) if Some(stats.mid) == peer.video_mid => {
                self.update_link(id, |link| link.jitter_ms = Some(stats.jitter as f32 / VIDEO_CLOCK_KHZ));
            }
            Event::MediaEgressStats(stats) if Some(stats.mid) == peer.video_mid => {
                if let Some(remote) = stats.remote {
                    let sequence = remote.maximum_sequence_number;
                    if peer.last_video_report.is_none_or(|previous| sequence > previous) {
                        peer.last_video_report = Some(sequence);
                        peer.receiving_video = self.sharing;
                    }
                }
                if self.sharing {
                    peer.video_loss = stats.loss.or(peer.video_loss);
                    self.report_viewers();
                }
            }
            _ => {}
        }
    }

    fn set_sharing(&mut self, sharing: bool) {
        self.sharing = sharing;
        for peer in self.peers.values_mut() {
            peer.receiving_video = false;
            peer.video_loss = None;
        }
        self.report_viewers();
        self.announce();
    }

    /// Receiver reports confirm video arrived. The worst reported loss drives automatic quality.
    fn report_viewers(&self) {
        let mut count = 0;
        let mut worst = 0.0_f32;
        for peer in self.peers.values().filter(|peer| peer.connected && peer.receiving_video) {
            count += 1;
            worst = worst.max(peer.video_loss.unwrap_or_default());
        }
        *self.shared.viewer_loss.lock().unwrap() = worst;
        self.shared.update(|view| view.receiving_peers = count);
    }

    fn drop_closed_peers(&mut self) {
        let closed: Vec<PeerId> = self.peers.iter().filter(|(_, p)| p.closed).map(|(id, _)| id.clone()).collect();
        let any_closed = !closed.is_empty();
        for id in closed {
            self.peers.remove(&id);
            // Presence stays: the offerer re-offers on its next retry.
            self.shared.update(|view| {
                if let Some(peer_view) = view.peers.get_mut(&id) {
                    // Restart the wait only after a drop: a peer that never connected keeps its
                    // original time, so the firewall hint does not vanish on each retry.
                    if peer_view.connected {
                        peer_view.connecting_since = Instant::now();
                    }
                    peer_view.connected = false;
                    peer_view.frame = None;
                }
            });
            let _ = self.audio_out.send(AudioMsg::Gone(id.clone()));
            let _ = self.video_out.send(ReceiverMsg::Gone(id));
        }
        if any_closed {
            self.report_viewers();
        }
    }

    fn handle_packet(&mut self, data: &[u8], source: SocketAddr) {
        if let Some(public) = self.stun.parse(data, source) {
            // A changed mapping only affects connections started from now on.
            self.public_addr = Some(public);
            return;
        }
        let destination = match &self.socket6 {
            Some(socket6) if source.is_ipv6() => socket6.local_addr().unwrap_or(self.local_addr),
            _ => self.local_addr,
        };
        let Ok(contents) = data.try_into() else { return };
        let input = Input::Receive(
            Instant::now(),
            Receive {
                proto: Protocol::Udp,
                source,
                destination,
                contents,
            },
        );
        // Late STUN answers and strays match no peer and are ignored.
        if let Some(peer) = self.peers.values_mut().find(|peer| peer.rtc.accepts(&input))
            && peer.rtc.handle_input(input).is_err()
        {
            peer.closed = true;
        }
    }

    fn handle_timeout(&mut self, now: Instant) {
        for peer in self.peers.values_mut() {
            if peer.rtc.handle_input(Input::Timeout(now)).is_err() {
                peer.closed = true;
            }
        }
    }

    fn send_video(&mut self, packet: Arc<[u8]>) {
        let now = Instant::now();
        let ticks_90khz = self.started.elapsed().as_micros() as u64 * 90 / 1000;
        let rtp_time = MediaTime::new(ticks_90khz, Frequency::NINETY_KHZ);

        for (id, peer) in self.peers.iter_mut().filter(|(_, peer)| peer.connected) {
            let Some(mid) = peer.video_mid else { continue };
            let Some(writer) = peer.rtc.writer(mid) else { continue };
            let Some(pt) = writer.payload_params().find(|p| p.spec().codec == Codec::H264).map(|p| p.pt()) else {
                continue;
            };
            if let Err(error) = writer.write(pt, now, rtp_time, packet.clone()) {
                eprintln!("[net] sending video to {id} failed: {error}");
            }
        }
    }

    fn send_audio(&mut self, packet: Arc<[u8]>) {
        let now = Instant::now();
        let ticks_48khz = self.started.elapsed().as_micros() as u64 * 48 / 1000;
        let rtp_time = MediaTime::new(ticks_48khz, Frequency::FORTY_EIGHT_KHZ);

        for (id, peer) in self.peers.iter_mut().filter(|(_, peer)| peer.connected) {
            let Some(mid) = peer.audio_mid else { continue };
            let Some(writer) = peer.rtc.writer(mid) else { continue };
            let Some(pt) = writer.payload_params().find(|p| p.spec().codec == Codec::Opus).map(|p| p.pt()) else {
                continue;
            };
            if let Err(error) = writer.write(pt, now, rtp_time, packet.clone()) {
                eprintln!("[net] sending audio to {id} failed: {error}");
            }
        }
    }
}

impl Net<'_> {
    fn update_link(&self, id: &PeerId, change: impl FnOnce(&mut LinkStats)) {
        self.shared.update(|view| {
            if let Some(peer_view) = view.peers.get_mut(id) {
                change(&mut peer_view.link);
            }
        });
    }
}

/// Hands a frame to the decoder without ever queueing more than it holds. Once a frame is
/// dropped, the following ones depend on it, so everything is skipped until a keyframe.
/// No keyframe is requested: that would cost every other viewer too. The sender's periodic
/// keyframe (`KEYFRAME_INTERVAL_SECS`) resumes this viewer alone.
fn forward_video(peer: &mut Peer, id: &PeerId, data: MediaData, video_out: &SyncSender<ReceiverMsg>) {
    if peer.awaiting_keyframe && !data.is_keyframe() {
        return;
    }
    match video_out.try_send(ReceiverMsg::Video(id.clone(), data.data)) {
        Ok(()) => peer.awaiting_keyframe = false,
        Err(TrySendError::Full(_)) => peer.awaiting_keyframe = true,
        Err(TrySendError::Disconnected(_)) => {}
    }
}

fn request_keyframe(peer: &mut Peer) {
    if peer.last_keyframe_request.is_some_and(|at| at.elapsed() < KEYFRAME_REQUEST_INTERVAL) {
        return;
    }
    let Some(mid) = peer.video_mid else { return };
    let Some(mut writer) = peer.rtc.writer(mid) else { return };
    if writer.request_keyframe(None, KeyframeRequestKind::Pli).is_ok() {
        peer.last_keyframe_request = Some(Instant::now());
    }
}

fn new_peer_view() -> PeerView {
    PeerView {
        nick: String::new(),
        sharing: false,
        connected: false,
        connecting_since: Instant::now(),
        frame: None,
        link: LinkStats::default(),
        receive: Default::default(),
    }
}
