//! BattlEye RCon protocol v2, which Arma Reforger uses for RCON.
//!
//! Every packet is `"BE"`, a CRC32 (little endian) of the rest, `0xFF`, a type byte and a payload.
//!
//! - Login (`0x00`): the client sends the password, the server answers `0x01` (ok) or `0x00`.
//! - Command (`0x01`): the client sends a sequence number and the command. The server answers with
//!   the same sequence number and the response, which may be split into several packets. An empty
//!   command is a keepalive.
//! - Server message (`0x02`): the server sends a sequence number and the message. The client has
//!   to acknowledge it with the same sequence number, or the server sends it again.

use std::fmt;

const LOGIN: u8 = 0x00;
const COMMAND: u8 = 0x01;
const MESSAGE: u8 = 0x02;
/// `"BE"`, CRC32, `0xFF`, type
const HEADER_LEN: usize = 8;

/// A packet from the server.
#[derive(Debug, PartialEq, Eq)]
pub enum Inbound {
    Login {
        success: bool,
    },
    Command {
        seq: u8,
        /// Set when the response is split into several packets
        part: Option<Part>,
        data: Vec<u8>,
    },
    Message {
        seq: u8,
        text: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Part {
    pub total: u8,
    pub index: u8,
}

#[derive(Debug, PartialEq, Eq)]
pub enum DecodeError {
    TooShort,
    BadHeader,
    BadChecksum,
    UnknownType(u8),
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DecodeError::TooShort => write!(f, "packet too short"),
            DecodeError::BadHeader => write!(f, "not a BattlEye RCon packet"),
            DecodeError::BadChecksum => write!(f, "checksum mismatch"),
            DecodeError::UnknownType(t) => write!(f, "unknown packet type {t:#04x}"),
        }
    }
}

pub fn login(password: &str) -> Vec<u8> {
    packet(LOGIN, password.as_bytes())
}

pub fn command(seq: u8, command: &str) -> Vec<u8> {
    let mut payload = Vec::with_capacity(command.len() + 1);
    payload.push(seq);
    payload.extend_from_slice(command.as_bytes());
    packet(COMMAND, &payload)
}

/// Acknowledges a server message.
pub fn ack(seq: u8) -> Vec<u8> {
    packet(MESSAGE, &[seq])
}

fn packet(kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_LEN + payload.len());
    out.extend_from_slice(b"BE");
    out.extend_from_slice(&[0; 4]);
    out.push(0xFF);
    out.push(kind);
    out.extend_from_slice(payload);
    let crc = crc32fast::hash(&out[6..]);
    out[2..6].copy_from_slice(&crc.to_le_bytes());
    out
}

pub fn decode(buf: &[u8]) -> Result<Inbound, DecodeError> {
    if buf.len() < HEADER_LEN {
        return Err(DecodeError::TooShort);
    }
    if &buf[..2] != b"BE" || buf[6] != 0xFF {
        return Err(DecodeError::BadHeader);
    }
    let crc = u32::from_le_bytes([buf[2], buf[3], buf[4], buf[5]]);
    if crc32fast::hash(&buf[6..]) != crc {
        return Err(DecodeError::BadChecksum);
    }

    let payload = &buf[HEADER_LEN..];
    match buf[7] {
        LOGIN => Ok(Inbound::Login {
            success: payload.first() == Some(&1),
        }),
        COMMAND => {
            let (&seq, rest) = payload.split_first().ok_or(DecodeError::TooShort)?;
            // A split response starts with 0x00, the number of packets and the packet's index.
            if let [0, total, index, data @ ..] = rest {
                Ok(Inbound::Command {
                    seq,
                    part: Some(Part {
                        total: *total,
                        index: *index,
                    }),
                    data: data.to_vec(),
                })
            } else {
                Ok(Inbound::Command {
                    seq,
                    part: None,
                    data: rest.to_vec(),
                })
            }
        }
        MESSAGE => {
            let (&seq, text) = payload.split_first().ok_or(DecodeError::TooShort)?;
            Ok(Inbound::Message {
                seq,
                text: String::from_utf8_lossy(text).into_owned(),
            })
        }
        other => Err(DecodeError::UnknownType(other)),
    }
}

/// Collects the packets of a split command response.
#[derive(Debug)]
pub struct Reassembly {
    parts: Vec<Option<Vec<u8>>>,
}

impl Reassembly {
    pub fn new(total: u8) -> Self {
        Reassembly {
            parts: vec![None; total.into()],
        }
    }

    /// Adds a packet and returns the whole response once every packet arrived.
    pub fn add(&mut self, part: Part, data: Vec<u8>) -> Option<Vec<u8>> {
        if usize::from(part.total) != self.parts.len() {
            return None;
        }
        *self.parts.get_mut(usize::from(part.index))? = Some(data);
        if self.parts.iter().any(Option::is_none) {
            return None;
        }
        Some(
            self.parts
                .iter_mut()
                .flat_map(|p| p.take().unwrap())
                .collect(),
        )
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// Builds a server packet, for tests that play the server.
    pub fn server_packet(kind: u8, payload: &[u8]) -> Vec<u8> {
        packet(kind, payload)
    }

    #[test]
    fn login_packet_layout() {
        let p = login("secret");
        assert_eq!(&p[..2], b"BE");
        assert_eq!(&p[6..8], &[0xFF, 0x00]);
        assert_eq!(&p[8..], b"secret");
        let crc = crc32fast::hash(&p[6..]);
        assert_eq!(&p[2..6], &crc.to_le_bytes());
    }

    #[test]
    fn command_packet_layout() {
        let p = command(7, "#players");
        assert_eq!(&p[6..9], &[0xFF, 0x01, 7]);
        assert_eq!(&p[9..], b"#players");
    }

    #[test]
    fn decodes_login_answers() {
        assert_eq!(
            decode(&server_packet(LOGIN, &[1])),
            Ok(Inbound::Login { success: true })
        );
        assert_eq!(
            decode(&server_packet(LOGIN, &[0])),
            Ok(Inbound::Login { success: false })
        );
    }

    #[test]
    fn decodes_single_and_split_responses() {
        assert_eq!(
            decode(&server_packet(COMMAND, b"\x03Players: 0")),
            Ok(Inbound::Command {
                seq: 3,
                part: None,
                data: b"Players: 0".to_vec()
            })
        );
        assert_eq!(
            decode(&server_packet(COMMAND, b"\x03\x00\x02\x01tail")),
            Ok(Inbound::Command {
                seq: 3,
                part: Some(Part { total: 2, index: 1 }),
                data: b"tail".to_vec()
            })
        );
        // Keepalive answer
        assert_eq!(
            decode(&server_packet(COMMAND, &[9])),
            Ok(Inbound::Command {
                seq: 9,
                part: None,
                data: vec![]
            })
        );
    }

    #[test]
    fn decodes_server_messages() {
        assert_eq!(
            decode(&server_packet(MESSAGE, b"\x05Player joined")),
            Ok(Inbound::Message {
                seq: 5,
                text: "Player joined".to_string()
            })
        );
    }

    #[test]
    fn rejects_broken_packets() {
        let mut p = server_packet(MESSAGE, b"\x05hello");
        assert_eq!(decode(&p[..5]), Err(DecodeError::TooShort));
        p[9] ^= 1;
        assert_eq!(decode(&p), Err(DecodeError::BadChecksum));
        assert_eq!(
            decode(b"XX\0\0\0\0\xff\x02\x05"),
            Err(DecodeError::BadHeader)
        );
        assert_eq!(
            decode(&server_packet(0x07, &[])),
            Err(DecodeError::UnknownType(7))
        );
    }

    #[test]
    fn reassembles_out_of_order_parts() {
        let mut r = Reassembly::new(3);
        assert_eq!(r.add(Part { total: 3, index: 2 }, b"c".to_vec()), None);
        assert_eq!(r.add(Part { total: 3, index: 0 }, b"a".to_vec()), None);
        assert_eq!(
            r.add(Part { total: 3, index: 1 }, b"b".to_vec()),
            Some(b"abc".to_vec())
        );
    }

    #[test]
    fn reassembly_ignores_parts_that_dont_fit() {
        let mut r = Reassembly::new(2);
        assert_eq!(r.add(Part { total: 3, index: 0 }, b"x".to_vec()), None);
        assert_eq!(r.add(Part { total: 2, index: 5 }, b"x".to_vec()), None);
        assert_eq!(r.add(Part { total: 2, index: 0 }, b"a".to_vec()), None);
        assert_eq!(
            r.add(Part { total: 2, index: 1 }, b"b".to_vec()),
            Some(b"ab".to_vec())
        );
    }
}
