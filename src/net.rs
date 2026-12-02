//! Peer connections: one UDP socket shared by all peers, one str0m `Rtc` per remote peer (full mesh).
//! Signaling (presence, offers, answers) goes through `signaling`; media goes peer to peer.

use std::collections::HashMap;
use std::hash::{BuildHasher, RandomState};
use std::net::{IpAddr, SocketAddr, UdpSocket as StdUdpSocket};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::Sender;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use str0m::change::{SdpAnswer, SdpOffer, SdpPendingOffer};
use str0m::format::Codec;
use str0m::media::{Direction, Frequency, KeyframeRequestKind, MediaKind, MediaTime, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc, RtcConfig};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;

use crate::receiver::ReceiverMsg;
use crate::room::{PeerView, Shared};
use crate::signaling::{Envelope, PeerId, Signal, Signaling};
use crate::stun;

const PRESENCE_INTERVAL: Duration = Duration::from_secs(3);
const PRESENCE_TIMEOUT: Duration = Duration::from_secs(10);
const OFFER_RETRY_AFTER: Duration = Duration::from_secs(8);
const KEYFRAME_REQUEST_INTERVAL: Duration = Duration::from_secs(1);
const STUN_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_DATAGRAM: usize = 2000;

pub enum NetCommand {
    /// One encoded H.264 frame, sent as-is to every connected peer.
    Video(Arc<[u8]>),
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

pub fn start(room: String, nick: String, shared: Arc<Shared>, video_out: Sender<ReceiverMsg>) -> NetHandle {
    let (commands_tx, commands_rx) = mpsc::unbounded_channel();
    thread::Builder::new()
        .name("net".into())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("failed to build network runtime");
            if let Err(error) = runtime.block_on(run(room, nick, &shared, video_out, commands_rx)) {
                shared.update(|view| view.status = format!("Network error: {error:#}"));
            }
        })
        .expect("failed to spawn network thread");
    NetHandle { commands: commands_tx }
}

async fn run(
    room: String,
    nick: String,
    shared: &Shared,
    video_out: Sender<ReceiverMsg>,
    mut commands: mpsc::UnboundedReceiver<NetCommand>,
) -> Result<()> {
    let my_id = random_peer_id();
    let (socket, local_addr, candidates) = open_socket().await?;
    let (signaling, mut signals) = Signaling::join(&room, my_id.clone()).await?;
    shared.update(|view| view.status = "Waiting for others to join…".into());

    let mut net = Net {
        my_id,
        nick,
        sharing: false,
        socket: socket.clone(),
        local_addr,
        candidates,
        started: Instant::now(),
        peers: HashMap::new(),
        last_seen: HashMap::new(),
        signaling,
        shared,
        video_out,
    };
    net.announce();

    let mut buf = vec![0u8; MAX_DATAGRAM];
    let mut next_presence = Instant::now() + PRESENCE_INTERVAL;
    loop {
        let deadline = net.drive().min(next_presence);
        tokio::select! {
            received = socket.recv_from(&mut buf) => {
                let (len, source) = received.context("receiving from UDP socket")?;
                net.handle_packet(&buf[..len], source);
            }
            Some(envelope) = signals.recv() => net.handle_signal(envelope),
            command = commands.recv() => match command {
                Some(NetCommand::Video(packet)) => net.send_video(packet),
                Some(NetCommand::SetSharing(sharing)) => {
                    net.sharing = sharing;
                    net.announce();
                }
                Some(NetCommand::Leave) | None => break,
            },
            () = tokio::time::sleep_until(deadline.into()) => {
                let now = Instant::now();
                net.handle_timeout(now);
                if now >= next_presence {
                    net.announce();
                    net.expire_silent_peers(now);
                    next_presence = now + PRESENCE_INTERVAL;
                }
            }
        }
    }

    net.signaling.send(None, Signal::Bye);
    tokio::time::sleep(Duration::from_millis(500)).await; // let the goodbye reach the relays
    net.signaling.shutdown().await;
    Ok(())
}

/// Binds the shared UDP socket and gathers our ICE candidates (LAN + public via STUN).
async fn open_socket() -> Result<(Arc<UdpSocket>, SocketAddr, Vec<Candidate>)> {
    let socket = UdpSocket::bind("0.0.0.0:0").await.context("binding UDP socket")?;
    let lan_ip = primary_lan_ip().context("no network connection")?;
    let local_addr = SocketAddr::new(lan_ip, socket.local_addr()?.port());

    let mut candidates = vec![Candidate::host(local_addr, "udp")?];
    match stun::discover(&socket, STUN_TIMEOUT).await {
        Some(public) if public != local_addr => {
            candidates.push(Candidate::server_reflexive(public, local_addr, "udp")?);
        }
        Some(_) => {}
        None => eprintln!("[net] STUN gave no answer; only LAN peers can connect"),
    }
    Ok((Arc::new(socket), local_addr, candidates))
}

/// Connecting a UDP socket sends nothing; it only makes the OS pick the outgoing interface.
fn primary_lan_ip() -> Option<IpAddr> {
    let probe = StdUdpSocket::bind("0.0.0.0:0").ok()?;
    probe.connect("1.1.1.1:80").ok()?;
    Some(probe.local_addr().ok()?.ip())
}

fn random_peer_id() -> PeerId {
    format!("{:016x}", RandomState::new().hash_one(Instant::now()))
}

struct Peer {
    rtc: Rtc,
    video_mid: Option<Mid>,
    pending_offer: Option<SdpPendingOffer>,
    created_at: Instant,
    connected: bool,
    closed: bool,
    last_keyframe_request: Option<Instant>,
}

impl Peer {
    fn new(rtc: Rtc, video_mid: Option<Mid>, pending_offer: Option<SdpPendingOffer>) -> Self {
        Self {
            rtc,
            video_mid,
            pending_offer,
            created_at: Instant::now(),
            connected: false,
            closed: false,
            last_keyframe_request: None,
        }
    }
}

struct Net<'a> {
    my_id: PeerId,
    nick: String,
    sharing: bool,
    socket: Arc<UdpSocket>,
    local_addr: SocketAddr,
    candidates: Vec<Candidate>,
    started: Instant,
    peers: HashMap<PeerId, Peer>,
    last_seen: HashMap<PeerId, Instant>,
    signaling: Signaling,
    shared: &'a Shared,
    video_out: Sender<ReceiverMsg>,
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
        self.last_seen.insert(from.clone(), Instant::now());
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
        let mid = change.add_media(MediaKind::Video, Direction::SendRecv, None, None, None);
        let Some((offer, pending)) = change.apply() else { return };
        self.peers.insert(to.clone(), Peer::new(rtc, Some(mid), Some(pending)));
        self.signaling.send(Some(to), Signal::Offer { sdp: offer.to_sdp_string() });
    }

    fn on_offer(&mut self, from: &PeerId, sdp: &str) {
        let Ok(offer) = SdpOffer::from_sdp_string(sdp) else { return };
        let mut rtc = self.new_rtc();
        let Ok(answer) = rtc.sdp_api().accept_offer(offer) else { return };
        // Replaces any stale connection: the offerer only re-offers when ours failed.
        self.peers.insert(from.clone(), Peer::new(rtc, None, None));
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
        let mut rtc = RtcConfig::new().clear_codecs().enable_h264(true).build(Instant::now());
        for candidate in &self.candidates {
            rtc.add_local_candidate(candidate.clone());
        }
        rtc
    }

    fn expire_silent_peers(&mut self, now: Instant) {
        let silent: Vec<PeerId> = self
            .last_seen
            .iter()
            .filter(|(_, seen)| now.duration_since(**seen) > PRESENCE_TIMEOUT)
            .map(|(id, _)| id.clone())
            .collect();
        for id in silent {
            self.remove_peer(&id);
        }
    }

    fn remove_peer(&mut self, id: &PeerId) {
        self.peers.remove(id);
        self.last_seen.remove(id);
        self.shared.update(|view| view.peers.remove(id));
        let _ = self.video_out.send(ReceiverMsg::Gone(id.clone()));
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
                        let _ = self.socket.try_send_to(&transmit.contents, transmit.destination);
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
            Event::MediaData(data) => {
                if !data.contiguous {
                    request_keyframe(peer); // lost packets: decoder needs a fresh start
                }
                let _ = self.video_out.send(ReceiverMsg::Video(id.clone(), data.data));
            }
            Event::KeyframeRequest(_) => self.shared.keyframe_wanted.store(true, Ordering::Relaxed),
            _ => {}
        }
    }

    fn drop_closed_peers(&mut self) {
        let closed: Vec<PeerId> = self.peers.iter().filter(|(_, p)| p.closed).map(|(id, _)| id.clone()).collect();
        for id in closed {
            self.peers.remove(&id);
            // Presence stays: the offerer re-offers on the next hello.
            self.shared.update(|view| {
                if let Some(peer_view) = view.peers.get_mut(&id) {
                    peer_view.connected = false;
                    peer_view.frame = None;
                }
            });
            let _ = self.video_out.send(ReceiverMsg::Gone(id));
        }
    }

    fn handle_packet(&mut self, data: &[u8], source: SocketAddr) {
        let Ok(contents) = data.try_into() else { return };
        let input = Input::Receive(
            Instant::now(),
            Receive {
                proto: Protocol::Udp,
                source,
                destination: self.local_addr,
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
        frame: None,
    }
}
