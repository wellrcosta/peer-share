//! Minimal STUN (RFC 5389) Binding client: asks a public server which address:port
//! our UDP socket appears as from the internet (the "server reflexive" address).

use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use tokio::net::UdpSocket;

const MAGIC_COOKIE: u32 = 0x2112_A442;
const BINDING_REQUEST: u16 = 0x0001;
const BINDING_SUCCESS: u16 = 0x0101;
const XOR_MAPPED_ADDRESS: u16 = 0x0020;
const HEADER_LEN: usize = 20;

pub const SERVERS: [&str; 2] = ["stun.l.google.com:19302", "stun.cloudflare.com:3478"];

/// Asks public STUN servers for our public address. The same request is reused as a keepalive,
/// so the NAT mapping (and the address we advertise) stays valid while we wait for peers.
pub struct Stun {
    servers: Vec<SocketAddr>,
    transaction_id: [u8; 12],
}

impl Stun {
    pub async fn resolve() -> Stun {
        let mut servers = Vec::new();
        for server in SERVERS {
            let Ok(mut addrs) = tokio::net::lookup_host(server).await else { continue };
            servers.extend(addrs.find(SocketAddr::is_ipv4));
        }
        let transaction_id = std::array::from_fn(|i| (std::process::id() as u8).wrapping_add((i as u8).wrapping_mul(31)));
        Stun { servers, transaction_id }
    }

    pub fn send(&self, socket: &UdpSocket) {
        let request = binding_request(self.transaction_id);
        for server in &self.servers {
            let _ = socket.try_send_to(&request, *server);
        }
    }

    /// Our public address, if `data` is an answer from one of our servers.
    pub fn parse(&self, data: &[u8], source: SocketAddr) -> Option<SocketAddr> {
        if !self.servers.contains(&source) {
            return None;
        }
        parse_binding_response(data, self.transaction_id)
    }

    /// Our public address as each server sees it (empty when none answered).
    /// Different answers mean a symmetric NAT, which hole punching cannot get through.
    pub async fn discover(&self, socket: &UdpSocket, timeout: Duration) -> Vec<SocketAddr> {
        self.send(socket);
        let mut answers: Vec<(SocketAddr, SocketAddr)> = Vec::new();
        let mut buf = [0u8; 512];
        let _ = tokio::time::timeout(timeout, async {
            while answers.len() < self.servers.len() {
                let (len, source) = match socket.recv_from(&mut buf).await {
                    Ok(received) => received,
                    // Windows reports an earlier send to a closed port here; the socket still works.
                    Err(error) if error.kind() == ErrorKind::ConnectionReset => continue,
                    Err(_) => return,
                };
                let Some(public) = self.parse(&buf[..len], source) else { continue };
                if !answers.iter().any(|(server, _)| *server == source) {
                    answers.push((source, public));
                }
            }
        })
        .await;
        answers.into_iter().map(|(_, public)| public).collect()
    }
}

fn binding_request(transaction_id: [u8; 12]) -> [u8; HEADER_LEN] {
    let mut message = [0u8; HEADER_LEN];
    message[0..2].copy_from_slice(&BINDING_REQUEST.to_be_bytes());
    // bytes 2..4: attribute length = 0
    message[4..8].copy_from_slice(&MAGIC_COOKIE.to_be_bytes());
    message[8..20].copy_from_slice(&transaction_id);
    message
}

fn parse_binding_response(message: &[u8], transaction_id: [u8; 12]) -> Option<SocketAddr> {
    if message.len() < HEADER_LEN
        || u16::from_be_bytes([message[0], message[1]]) != BINDING_SUCCESS
        || message[4..8] != MAGIC_COOKIE.to_be_bytes()
        || message[8..20] != transaction_id
    {
        return None;
    }

    let mut attributes = &message[HEADER_LEN..];
    while attributes.len() >= 4 {
        let kind = u16::from_be_bytes([attributes[0], attributes[1]]);
        let len = u16::from_be_bytes([attributes[2], attributes[3]]) as usize;
        let value = attributes.get(4..4 + len)?;
        if kind == XOR_MAPPED_ADDRESS {
            return parse_xor_mapped_address(value, transaction_id);
        }
        let padded = (len + 3) & !3; // attributes are 32-bit aligned
        attributes = attributes.get(4 + padded..)?;
    }
    None
}

fn parse_xor_mapped_address(value: &[u8], transaction_id: [u8; 12]) -> Option<SocketAddr> {
    let family = *value.get(1)?;
    let port = u16::from_be_bytes([*value.get(2)?, *value.get(3)?]) ^ (MAGIC_COOKIE >> 16) as u16;
    let ip = match family {
        0x01 => {
            let raw = u32::from_be_bytes(value.get(4..8)?.try_into().ok()?);
            IpAddr::V4(Ipv4Addr::from(raw ^ MAGIC_COOKIE))
        }
        0x02 => {
            let mut key = [0u8; 16];
            key[..4].copy_from_slice(&MAGIC_COOKIE.to_be_bytes());
            key[4..].copy_from_slice(&transaction_id);
            let raw: [u8; 16] = value.get(4..20)?.try_into().ok()?;
            IpAddr::V6(Ipv6Addr::from(std::array::from_fn::<u8, 16, _>(|i| raw[i] ^ key[i])))
        }
        _ => return None,
    };
    Some(SocketAddr::new(ip, port))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn binding_response(transaction_id: [u8; 12], ip: Ipv4Addr, port: u16) -> Vec<u8> {
        let mut response = binding_request(transaction_id).to_vec();
        response[0..2].copy_from_slice(&BINDING_SUCCESS.to_be_bytes());
        response[2..4].copy_from_slice(&12u16.to_be_bytes());
        response.extend_from_slice(&XOR_MAPPED_ADDRESS.to_be_bytes());
        response.extend_from_slice(&8u16.to_be_bytes());
        response.extend_from_slice(&[0, 0x01]);
        response.extend_from_slice(&(port ^ (MAGIC_COOKIE >> 16) as u16).to_be_bytes());
        response.extend_from_slice(&(u32::from(ip) ^ MAGIC_COOKIE).to_be_bytes());
        response
    }

    #[test]
    fn parses_xor_mapped_ipv4_response() {
        let transaction_id = [7u8; 12];
        let public = SocketAddr::from(([203, 0, 113, 9], 54321));
        let response = binding_response(transaction_id, Ipv4Addr::new(203, 0, 113, 9), 54321);

        assert_eq!(parse_binding_response(&response, transaction_id), Some(public));
        assert_eq!(parse_binding_response(&response, [8u8; 12]), None);
    }

    /// On Windows the closed port makes the next receive fail with ConnectionReset (10054).
    #[tokio::test]
    async fn discover_survives_a_closed_port() {
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let closed = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let closed_addr = closed.local_addr().unwrap();
        drop(closed);

        let transaction_id = [7u8; 12];
        let stun = Stun { servers: vec![closed_addr, server.local_addr().unwrap()], transaction_id };
        let answer_late = async {
            let mut buf = [0u8; 512];
            let (_, source) = server.recv_from(&mut buf).await.unwrap();
            tokio::time::sleep(Duration::from_millis(200)).await;
            let response = binding_response(transaction_id, Ipv4Addr::new(203, 0, 113, 9), 54321);
            server.send_to(&response, source).await.unwrap();
        };

        client.writable().await.unwrap();
        let (answers, ()) = tokio::join!(stun.discover(&client, Duration::from_secs(2)), answer_late);
        assert_eq!(answers, [SocketAddr::from(([203, 0, 113, 9], 54321))]);
    }
}
