//! 그랜드체이스's network server (LGT `0002D176`), answered in process.
//!
//! Entering the 특별상점 opens an LGT billing socket - `MC_netSocketConnect`
//! in billing mode 1 to `210.217.196.90:10022` - and writes its requests
//! through the carrier gateway's header. The server is long gone; dialed, the
//! login went unanswered and the title sat waiting for it.
//!
//! The protocol is 트릭스터's (see [`crate::trickster`]): a frame each way is
//! `[u16le length][u16le command][body]`, the length counting the body alone,
//! and a reply's body opens with a result byte, 0 for success. This build,
//! though, answers every request at its command plus one: the reader at
//! `0x20640` dispatches only on even commands (`0x192` for the login, `0x2be`
//! for the notices, ...), and a reply at the request's own command falls
//! through to its error path. The sender is `0x1febc`, which switches on the
//! command at `0x163683c`.
//!
//! - `0x191`, the login: the handset's twelve-byte number. The reply's sixteen
//!   bytes are the player's network ID (`0x20b66` copies them to `0x1637588`,
//!   the buffer the ID entry screen types into), and the session state goes to
//!   2, logged in. A result of `0x29` would mean no ID yet, and send the player
//!   to pick one with `0x193` (the duplicate check) and `0x195` (the sign-up);
//!   both are answered as accepted, in case a device gets there.
//! - `0x2bd`, the notices: a u32, then a count of strings (`0x20f62`); none.
//! - `0x65`, a purchase: `0x207ac` keeps the reply's data, and `0x19218` reads
//!   its third byte as a count of online coupons, which there is nothing behind
//!   any more; none, so the title hands the item over itself.
//! - The lists the town reads - the market's goods (`0x12d`, `0x1f5`,
//!   `0x1fb`, parsed at `0x20880`) and the special goods (`0x25b`, at
//!   `0x20c38`) - each open with a count byte; all are answered empty.
//!
//! Every other request is left unanswered and traced, so a device log names
//! the next one to shape.

use alloc::vec::Vec;

/// The title's application id.
pub const AID: &str = "0002D176";

const HEADER: usize = 4;

const LOG_IN: u16 = 0x191;
const CHECK_ID: u16 = 0x193;
const SIGN_UP: u16 = 0x195;
const NOTICES: u16 = 0x2bd;
const PURCHASE: u16 = 0x65;
const MARKET_LISTS: [u16; 3] = [0x12d, 0x1f5, 0x1fb];
const SPECIAL_GOODS: u16 = 0x25b;

/// The result byte a successful reply opens its body with.
const OK: u8 = 0;

/// The network ID the login hands back: `미니모바일` in EUC-KR, padded with
/// NULs to the sixteen bytes the title keeps.
const NETWORK_ID: [u8; 16] = [0xb9, 0xcc, 0xb4, 0xcf, 0xb8, 0xf0, 0xb9, 0xd9, 0xc0, 0xcf, 0, 0, 0, 0, 0, 0];

/// The reply to one request frame, for the requests this knows.
pub fn response(request: &[u8]) -> Option<Vec<u8>> {
    let length = u16::from_le_bytes([*request.first()?, *request.get(1)?]) as usize;
    let command = u16::from_le_bytes([*request.get(2)?, *request.get(3)?]);
    if request.len() != HEADER + length {
        return None;
    }

    let data: Vec<u8> = match command {
        LOG_IN => {
            tracing::info!("그랜드체이스 network: logged in");
            NETWORK_ID.to_vec()
        }
        CHECK_ID | SIGN_UP => Vec::new(),
        // A u32, then how many strings follow: none.
        NOTICES => alloc::vec![0, 0, 0, 0, 0],
        PURCHASE => {
            tracing::info!("그랜드체이스 shop: purchase granted");
            // Two bytes the title only keeps, then no coupons.
            alloc::vec![0, 0, 0]
        }
        // A count of entries: none.
        SPECIAL_GOODS => alloc::vec![0],
        _ if MARKET_LISTS.contains(&command) => alloc::vec![0],
        _ => return None,
    };

    Some(reply(command + 1, &data))
}

fn reply(command: u16, data: &[u8]) -> Vec<u8> {
    let length = 1 + data.len();
    let mut reply = Vec::with_capacity(HEADER + length);
    reply.extend_from_slice(&(length as u16).to_le_bytes());
    reply.extend_from_slice(&command.to_le_bytes());
    reply.push(OK);
    reply.extend_from_slice(data);

    reply
}

#[cfg(test)]
mod tests {
    use super::{NETWORK_ID, response};

    /// The login off the device log: the handset's number, twelve bytes.
    const LOG_IN: [u8; 16] = [
        0x0c, 0x00, 0x91, 0x01, b'0', b'1', b'1', b'1', b'1', b'1', b'1', b'1', b'1', b'1', b'1', b'2',
    ];

    #[test]
    fn the_login_is_answered_at_the_next_command_with_an_id() {
        let reply = response(&LOG_IN).unwrap();

        assert_eq!(&reply[..4], &[17, 0, 0x92, 0x01]);
        assert_eq!(reply[4], 0, "success");
        assert_eq!(&reply[5..], &NETWORK_ID);
    }

    #[test]
    fn the_notices_come_back_empty() {
        let mut request = alloc::vec![0x10, 0x00, 0xbd, 0x02];
        request.extend_from_slice(&NETWORK_ID);

        assert_eq!(response(&request).unwrap(), [6, 0, 0xbe, 0x02, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn a_purchase_is_granted_with_no_coupons() {
        let purchase = [
            0x0d, 0x00, 0x65, 0x00, b'0', b'1', b'1', b'1', b'1', b'1', b'1', b'1', b'1', b'1', b'1', b'2', 0x07,
        ];

        assert_eq!(response(&purchase).unwrap(), [4, 0, 0x66, 0x00, 0, 0, 0, 0]);
    }

    #[test]
    fn the_lists_come_back_empty() {
        for command in [0x12du16, 0x1f5, 0x1fb, 0x25b] {
            let [low, high] = command.to_le_bytes();
            let reply = response(&[0, 0, low, high]).unwrap();

            assert_eq!(reply, [2, 0, low + 1, high, 0, 0]);
        }
    }

    #[test]
    fn an_unknown_or_cut_frame_is_left_alone() {
        assert!(response(&[0x00, 0x00, 0x21, 0x03]).is_none());
        assert!(response(&LOG_IN[..5]).is_none());
    }
}
