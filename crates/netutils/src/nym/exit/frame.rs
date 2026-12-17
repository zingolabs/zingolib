//! Network-requester wire format (nym-socks5-requests 3.0, versioned interface 3)
//!
//! - request: `INTERFACE_VERSION || PROVIDER_DATA || SOCKS5_VERSION || flag || body`
//! - response: same three-byte prefix (legacy unversioned replies rejected)

/// Stream id the exit echoes on every reply
pub(super) type ConnectionId = u64;

const INTERFACE_VERSION: u8 = 3;
const PROVIDER_DATA: u8 = 1;
const SOCKS5_VERSION: u8 = 3;
const PREFIX: [u8; 3] = [INTERFACE_VERSION, PROVIDER_DATA, SOCKS5_VERSION];

const CONNECT: u8 = 0;
const SEND: u8 = 1;
const NETWORK_DATA: u8 = 1;
const CONNECTION_ERROR: u8 = 2;

/// `closed (1) || conn_id (8) || seq (8)` (response order; requests put `conn_id` first)
const DATA_HEADER_LEN: usize = 17;

/// Self-ping `PING || nonce (8)`: first byte under `INTERFACE_VERSION` = never a reply's prefix
const PING: [u8; 4] = *b"\0zlp";

pub(super) fn ping(nonce: u64) -> Vec<u8> {
    [PING.as_slice(), &nonce.to_be_bytes()].concat()
}

pub(super) fn ping_nonce(bytes: &[u8]) -> Option<u64> {
    let nonce = bytes.strip_prefix(&PING)?;
    Some(u64::from_be_bytes(nonce.try_into().ok()?))
}

/// Decoded exit → client message for one stream
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Reply {
    Data {
        seq: u64,
        closed: bool,
        data: Vec<u8>,
    },
    Refused(String),
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(super) enum FrameError {
    #[error("reply shorter than its header")]
    Truncated,
    #[error("reply prefix {0:?} is not versioned provider data")]
    Prefix([u8; 3]),
    #[error("unhandled reply flag {0}")]
    Flag(u8),
    #[error("connection error message is not utf-8")]
    Utf8,
}

/// `Connect { conn_id, remote, return_address: None }` (replies over SURBs only)
///
/// - `None` when `remote` exceeds the u16 length field
pub(super) fn connect(conn_id: ConnectionId, remote: &str) -> Option<Vec<u8>> {
    let len = u16::try_from(remote.len()).ok()?;
    let mut bytes = Vec::with_capacity(PREFIX.len() + 11 + remote.len());
    bytes.extend_from_slice(&PREFIX);
    bytes.push(CONNECT);
    bytes.extend_from_slice(&conn_id.to_be_bytes());
    bytes.extend_from_slice(&len.to_be_bytes());
    bytes.extend_from_slice(remote.as_bytes());
    Some(bytes)
}

/// `Send(SocketData)`: empty `data` + `!closed` = keepalive, `closed` = local half closed
pub(super) fn send(conn_id: ConnectionId, seq: u64, closed: bool, data: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(PREFIX.len() + 1 + DATA_HEADER_LEN + data.len());
    bytes.extend_from_slice(&PREFIX);
    bytes.push(SEND);
    bytes.extend_from_slice(&conn_id.to_be_bytes());
    bytes.push(u8::from(closed));
    bytes.extend_from_slice(&seq.to_be_bytes());
    bytes.extend_from_slice(data);
    bytes
}

pub(super) fn decode(bytes: &[u8]) -> Result<(ConnectionId, Reply), FrameError> {
    let (prefix, rest) = bytes
        .split_first_chunk::<3>()
        .ok_or(FrameError::Truncated)?;
    if prefix[0] < INTERFACE_VERSION || prefix[1] != PROVIDER_DATA || prefix[2] < SOCKS5_VERSION {
        return Err(FrameError::Prefix(*prefix));
    }
    let (&flag, body) = rest.split_first().ok_or(FrameError::Truncated)?;
    match flag {
        NETWORK_DATA => {
            let (header, data) = body
                .split_first_chunk::<DATA_HEADER_LEN>()
                .ok_or(FrameError::Truncated)?;
            let (closed, ids) = header.split_first().expect("17-byte header");
            let (conn_id, seq) = ids.split_at(8);
            Ok((
                u64::from_be_bytes(conn_id.try_into().expect("8 bytes")),
                Reply::Data {
                    seq: u64::from_be_bytes(seq.try_into().expect("8 bytes")),
                    closed: *closed != 0,
                    data: data.to_vec(),
                },
            ))
        }
        CONNECTION_ERROR => {
            let (conn_id, message) = body.split_first_chunk::<8>().ok_or(FrameError::Truncated)?;
            let message = String::from_utf8(message.to_vec()).map_err(|_| FrameError::Utf8)?;
            Ok((u64::from_be_bytes(*conn_id), Reply::Refused(message)))
        }
        other => Err(FrameError::Flag(other)),
    }
}
