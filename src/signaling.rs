//! Room signaling over public Nostr relays: no server of our own.
//! Everything is signed and NIP-44 encrypted with a key derived from the room name,
//! so relays (and anyone not knowing the room name) see only opaque blobs.
//! Events use an ephemeral kind: relays forward them live and never store them, so the
//! subscription needs no `since` (which would compare against each peer's own clock).

use anyhow::{Context, Result};
use bitcoin_hashes::sha256;
use nostr::nips::nip44;
use nostr_sdk::prelude::*;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

const EVENT_KIND: u16 = 25731;
const KEY_DOMAIN: &str = "peer-share/v1/room/";
const RELAYS: [&str; 4] = [
    "wss://relay.damus.io",
    "wss://nos.lol",
    "wss://relay.primal.net",
    "wss://nostr.mom",
];

pub type PeerId = String;

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Signal {
    Hello { nick: String, sharing: bool },
    Bye,
    Offer { sdp: String },
    Answer { sdp: String },
}

#[derive(Serialize, Deserialize, Debug)]
pub struct Envelope {
    pub from: PeerId,
    pub to: Option<PeerId>,
    pub signal: Signal,
}

#[derive(Clone)]
pub struct Signaling {
    client: Client,
    room_keys: Keys,
    my_id: PeerId,
}

impl Signaling {
    /// Connects to the relays and returns a handle plus a stream of messages for us.
    /// An empty password keeps the key of rooms made before passwords existed.
    pub async fn join(room: &str, password: &str, my_id: PeerId) -> Result<(Signaling, mpsc::UnboundedReceiver<Envelope>)> {
        let room_keys = room_keys(room, password)?;
        let client = Client::default();
        for relay in RELAYS {
            client.add_relay(relay).await.with_context(|| format!("adding relay {relay}"))?;
        }
        client.connect().await;

        let filter = Filter::new()
            .author(room_keys.public_key())
            .kind(Kind::Custom(EVENT_KIND));
        client.subscribe(filter).await.context("subscribing to room")?;

        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(forward_messages(client.clone(), room_keys.clone(), my_id.clone(), tx));
        Ok((Signaling { client, room_keys, my_id }, rx))
    }

    /// Fire-and-forget: never blocks the caller's media loop on relay round-trips.
    pub fn send(&self, to: Option<&str>, signal: Signal) {
        let envelope = Envelope {
            from: self.my_id.clone(),
            to: to.map(str::to_owned),
            signal,
        };
        let this = self.clone();
        tokio::spawn(async move {
            if let Err(error) = this.publish(&envelope).await {
                eprintln!("[signaling] send failed: {error:#}");
            }
        });
    }

    async fn publish(&self, envelope: &Envelope) -> Result<()> {
        let json = serde_json::to_string(envelope)?;
        let secret = self.room_keys.secret_key();
        let content = nip44::encrypt(secret, &self.room_keys.public_key(), json, nip44::Version::V2)?;
        // A skewed local clock would get the event rejected by relays.
        let created_at = Timestamp::from_secs(crate::update::corrected_unix_now());
        let event = EventBuilder::new(Kind::Custom(EVENT_KIND), content)
            .custom_created_at(created_at)
            .finalize(&self.room_keys)?;
        self.client.send_event(&event).await?;
        Ok(())
    }

    pub async fn shutdown(&self) {
        self.client.shutdown().await;
    }
}

async fn forward_messages(client: Client, room_keys: Keys, my_id: PeerId, tx: mpsc::UnboundedSender<Envelope>) {
    let mut notifications = client.notifications();
    while let Some(notification) = notifications.next().await {
        let ClientNotification::Event { event, .. } = notification else { continue };
        let Some(envelope) = open_envelope(&event, &room_keys) else { continue };
        let for_us = envelope.from != my_id && envelope.to.as_ref().is_none_or(|to| *to == my_id);
        if for_us && tx.send(envelope).is_err() {
            return; // room left
        }
    }
}

fn open_envelope(event: &Event, room_keys: &Keys) -> Option<Envelope> {
    if event.pubkey != room_keys.public_key() {
        return None;
    }
    let json = nip44::decrypt(room_keys.secret_key(), &room_keys.public_key(), &event.content).ok()?;
    serde_json::from_str(&json).ok()
}

/// Someone with the wrong password derives other keys, so they never even see the room.
fn room_keys(room: &str, password: &str) -> Result<Keys> {
    let seed = if password.is_empty() { format!("{KEY_DOMAIN}{room}") } else { format!("{KEY_DOMAIN}{room}\0{password}") };
    let digest = sha256::Hash::hash(seed.as_bytes());
    let secret = SecretKey::from_slice(digest.as_byte_array())?;
    Ok(Keys::new(secret))
}
