//! Room signaling through our own server (peer-share-signal): presence and the offers and answers
//! that set up each peer connection. Media never goes through it.
//!
//! The server sees a hash of the room name and password, our peer id, and opaque payloads:
//! every payload is encrypted with a key derived from the room name and password, so only
//! people who know both can read or forge them. Presence comes from the server, which tells
//! the room as soon as a connection opens or drops: no heartbeats, no clocks.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use chacha20poly1305::aead::{Aead, AeadCore, KeyInit, OsRng};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

const DEFAULT_SERVER_URL: &str = "wss://peer-share.wreislab.com";
/// Points the app at another server, e.g. a local one while developing.
const SERVER_URL_ENV: &str = "PEER_SHARE_SIGNAL_URL";
/// Must match the server's; it refuses other versions.
const PROTOCOL_VERSION: u32 = 1;
const ROOM_ID_DOMAIN: &str = "peer-share/v2/room-id/";
const ROOM_KEY_DOMAIN: &str = "peer-share/v2/room-key/";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const RECONNECT_FIRST_DELAY: Duration = Duration::from_secs(1);
const RECONNECT_MAX_DELAY: Duration = Duration::from_secs(15);

pub type PeerId = String;
type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Signal {
    Hello { nick: String, sharing: bool },
    Bye,
    Offer { sdp: String },
    Answer { sdp: String },
}

#[derive(Debug)]
pub struct Envelope {
    pub from: PeerId,
    pub signal: Signal,
}

pub enum SignalEvent {
    Message(Envelope),
    /// Back after losing the server: `peers` is who is in the room now. Anyone else left
    /// while we were away, and the others may have dropped us, so we should say hello again.
    Rejoined { peers: Vec<PeerId> },
}

/// Copy of the server's protocol (peer-share-signal, `src/protocol.rs`).
#[derive(Serialize, Debug)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ClientMessage<'a> {
    Join { version: u32, room: &'a str, peer: &'a str },
    Signal { to: Option<&'a str>, data: String },
}

#[derive(Deserialize, Debug)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ServerMessage {
    Joined { peers: Vec<PeerId> },
    PeerJoined {},
    PeerLeft { peer: PeerId },
    Signal { from: PeerId, data: String },
    Error { message: String },
}

struct Outgoing {
    to: Option<PeerId>,
    signal: Signal,
}

pub struct Signaling {
    outgoing: mpsc::UnboundedSender<Outgoing>,
    task: JoinHandle<()>,
}

impl Signaling {
    /// Joins the room on the server; fails if the first connection does. Later drops are
    /// retried in the background until `shutdown`.
    pub async fn join(room: &str, password: &str, my_id: PeerId) -> Result<(Signaling, mpsc::UnboundedReceiver<SignalEvent>)> {
        let keys = RoomKeys::derive(room, password);
        let url = std::env::var(SERVER_URL_ENV).unwrap_or_else(|_| DEFAULT_SERVER_URL.to_owned());
        let (socket, _) = connect(&url, &keys.room_id, &my_id).await?;
        let (events, events_rx) = mpsc::unbounded_channel();
        let (outgoing, outgoing_rx) = mpsc::unbounded_channel();
        let connection = Connection { url, keys, my_id, events, outgoing: outgoing_rx };
        let task = tokio::spawn(connection.run(socket));
        Ok((Signaling { outgoing, task }, events_rx))
    }

    /// Fire-and-forget. Messages sent while the server is unreachable are dropped: offers are
    /// retried by the caller and hellos are repeated after reconnecting.
    pub fn send(&self, to: Option<&str>, signal: Signal) {
        let _ = self.outgoing.send(Outgoing { to: to.map(str::to_owned), signal });
    }

    /// Closes the connection, which tells the room we left.
    pub async fn shutdown(self) {
        drop(self.outgoing);
        let _ = tokio::time::timeout(Duration::from_secs(2), self.task).await;
    }
}

struct Connection {
    url: String,
    keys: RoomKeys,
    my_id: PeerId,
    events: mpsc::UnboundedSender<SignalEvent>,
    outgoing: mpsc::UnboundedReceiver<Outgoing>,
}

impl Connection {
    async fn run(mut self, mut socket: Socket) {
        loop {
            match self.relay(&mut socket).await {
                Ended::Left => {
                    let _ = socket.close(None).await;
                    return;
                }
                Ended::Lost => eprintln!("[signaling] lost the server, reconnecting"),
            }
            let Some((new_socket, peers)) = self.reconnect().await else { return };
            socket = new_socket;
            if self.events.send(SignalEvent::Rejoined { peers }).is_err() {
                return;
            }
        }
    }

    /// Passes messages both ways until the room is left or the connection drops.
    async fn relay(&mut self, socket: &mut Socket) -> Ended {
        loop {
            tokio::select! {
                outgoing = self.outgoing.recv() => {
                    let Some(outgoing) = outgoing else { return Ended::Left };
                    let data = self.keys.seal(&outgoing.signal);
                    let message = ClientMessage::Signal { to: outgoing.to.as_deref(), data };
                    if socket.send(to_frame(&message)).await.is_err() {
                        return Ended::Lost;
                    }
                }
                frame = socket.next() => {
                    let Some(Ok(frame)) = frame else { return Ended::Lost };
                    if !self.handle_frame(frame) {
                        return Ended::Left;
                    }
                }
            }
        }
    }

    /// False once nobody listens to our events any more (room left).
    fn handle_frame(&self, frame: Message) -> bool {
        let Message::Text(text) = frame else { return true }; // pings are answered by tungstenite
        let envelope = match serde_json::from_str(&text) {
            Ok(ServerMessage::Signal { from, data }) => match self.keys.open(&data) {
                Some(signal) => Envelope { from, signal },
                None => return true, // not from someone who knows the room's password
            },
            Ok(ServerMessage::PeerLeft { peer }) => Envelope { from: peer, signal: Signal::Bye },
            // Newcomers say hello themselves; the answer to our own join comes from `connect`.
            Ok(ServerMessage::PeerJoined { .. } | ServerMessage::Joined { .. }) => return true,
            Ok(ServerMessage::Error { message }) => {
                eprintln!("[signaling] server: {message}");
                return true;
            }
            Err(_) => return true,
        };
        self.events.send(SignalEvent::Message(envelope)).is_ok()
    }

    /// Tries again with growing pauses until it works, or the room is left meanwhile.
    async fn reconnect(&mut self) -> Option<(Socket, Vec<PeerId>)> {
        let mut delay = RECONNECT_FIRST_DELAY;
        loop {
            tokio::time::sleep(delay).await;
            // Whatever piled up while offline is stale by now.
            loop {
                match self.outgoing.try_recv() {
                    Ok(_) => {}
                    Err(mpsc::error::TryRecvError::Empty) => break,
                    Err(mpsc::error::TryRecvError::Disconnected) => return None,
                }
            }
            match connect(&self.url, &self.keys.room_id, &self.my_id).await {
                Ok(joined) => return Some(joined),
                Err(error) => eprintln!("[signaling] reconnect failed: {error:#}"),
            }
            delay = (delay * 2).min(RECONNECT_MAX_DELAY);
        }
    }
}

enum Ended {
    Left,
    Lost,
}

/// Opens the WebSocket and joins; returns the socket and who else is in the room.
async fn connect(url: &str, room_id: &str, my_id: &str) -> Result<(Socket, Vec<PeerId>)> {
    let attempt = async {
        let (mut socket, _) = tokio_tungstenite::connect_async(url).await.context("connecting to the PeerShare server")?;
        let join = ClientMessage::Join { version: PROTOCOL_VERSION, room: room_id, peer: my_id };
        socket.send(to_frame(&join)).await.context("joining the room")?;
        while let Some(frame) = socket.next().await {
            let Message::Text(text) = frame.context("joining the room")? else { continue };
            match serde_json::from_str(&text) {
                Ok(ServerMessage::Joined { peers }) => return Ok((socket, peers)),
                Ok(ServerMessage::Error { message }) => bail!("{message}"),
                _ => bail!("unexpected answer from the PeerShare server"),
            }
        }
        bail!("the PeerShare server closed the connection")
    };
    tokio::time::timeout(CONNECT_TIMEOUT, attempt).await.context("the PeerShare server did not answer")?
}

fn to_frame(message: &ClientMessage) -> Message {
    Message::text(serde_json::to_string(message).expect("client messages always serialize"))
}

/// Everything derived from the room name and password. Someone with the wrong password gets
/// other keys, so they land in an empty room of their own.
struct RoomKeys {
    /// What the server knows the room by.
    room_id: String,
    cipher: XChaCha20Poly1305,
}

impl RoomKeys {
    fn derive(room: &str, password: &str) -> RoomKeys {
        let hash = |domain: &str| Sha256::digest(format!("{domain}{room}\0{password}"));
        let room_id = hash(ROOM_ID_DOMAIN).iter().map(|byte| format!("{byte:02x}")).collect();
        let key = hash(ROOM_KEY_DOMAIN);
        RoomKeys { room_id, cipher: XChaCha20Poly1305::new_from_slice(&key).expect("SHA-256 output is a valid key") }
    }

    /// Base64 of a random nonce followed by the ciphertext of the signal's JSON.
    fn seal(&self, signal: &Signal) -> String {
        let json = serde_json::to_vec(signal).expect("signals always serialize");
        let nonce = XChaCha20Poly1305::generate_nonce(&mut OsRng);
        let ciphertext = self.cipher.encrypt(&nonce, json.as_slice()).expect("encrypting in memory does not fail");
        BASE64.encode([nonce.as_slice(), &ciphertext].concat())
    }

    /// None for anything not sealed with this room's key.
    fn open(&self, data: &str) -> Option<Signal> {
        let bytes = BASE64.decode(data).ok()?;
        if bytes.len() < 24 {
            return None;
        }
        let (nonce, ciphertext) = bytes.split_at(24);
        let json = self.cipher.decrypt(XNonce::from_slice(nonce), ciphertext).ok()?;
        serde_json::from_slice(&json).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_same_room_and_password_can_open_a_signal() {
        let keys = RoomKeys::derive("lagmaldito", "");
        let sealed = keys.seal(&Signal::Offer { sdp: "v=0".into() });

        let same = RoomKeys::derive("lagmaldito", "");
        assert!(matches!(same.open(&sealed), Some(Signal::Offer { sdp }) if sdp == "v=0"));
        assert!(RoomKeys::derive("lagmaldito", "secret").open(&sealed).is_none());
        assert!(RoomKeys::derive("lagmaldito1", "").open(&sealed).is_none());
        assert!(keys.open("not base64!").is_none());
    }

    #[test]
    fn the_password_changes_the_room_the_server_sees() {
        let open = RoomKeys::derive("room", "");
        let locked = RoomKeys::derive("room", "secret");
        assert_ne!(open.room_id, locked.room_id);
        assert_eq!(open.room_id.len(), 64);
        assert!(!open.room_id.contains("room"));
    }

    async fn next_message(events: &mut mpsc::UnboundedReceiver<SignalEvent>) -> Envelope {
        loop {
            let event = tokio::time::timeout(Duration::from_secs(10), events.recv()).await.expect("an event in time");
            if let Some(SignalEvent::Message(envelope)) = event {
                return envelope;
            }
        }
    }

    #[tokio::test]
    #[ignore = "talks to a real signaling server: PEER_SHARE_SIGNAL_URL, or the public one"]
    async fn two_peers_meet_through_the_server_and_see_each_other_leave() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let room = format!("test-{}", std::process::id());
        let (alice, mut alice_events) = Signaling::join(&room, "pw", "alice".into()).await.unwrap();
        let (bob, mut bob_events) = Signaling::join(&room, "pw", "bob".into()).await.unwrap();

        bob.send(None, Signal::Hello { nick: "Bob".into(), sharing: true });
        let hello = next_message(&mut alice_events).await;
        assert_eq!(hello.from, "bob");
        assert!(matches!(hello.signal, Signal::Hello { nick, sharing: true } if nick == "Bob"));

        alice.send(Some("bob"), Signal::Offer { sdp: "v=0".into() });
        assert!(matches!(next_message(&mut bob_events).await.signal, Signal::Offer { sdp } if sdp == "v=0"));

        bob.shutdown().await;
        let bye = next_message(&mut alice_events).await;
        assert_eq!(bye.from, "bob");
        assert!(matches!(bye.signal, Signal::Bye));
        alice.shutdown().await;
    }
}
