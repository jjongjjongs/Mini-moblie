//! 크림슨하트's network server (SKT `0093472441`, ANB Games), reached through
//! Nexon's GXG gateway ([`super::gxg`]).
//!
//! The title asks the gateway to carry it to `121.254.169.66`, port `34010`.
//! Every frame either way is a 16-byte head and a NUL-terminated JSON object,
//! as `0x1b03b0` builds them:
//!
//! ```text
//! [0..2]    u16le length of the whole frame
//! [2]       1
//! [3]       the command
//! [4..12]   zero
//! [12..14]  u16le 0xff
//! [14..16]  zero
//! ```
//!
//! An answer comes back under the command it answers. The 유료 상점 (프리미엄
//! 샵) speaks three:
//!
//! - `0x80`, the catalogue: `{"phone_no", "type"}`, sent at `0x17ffa4` when the
//!   shop opens. `0x175c44` reads `err`, zero for success, and then `product`,
//!   up to 24 objects of `idx`, `name`, `price`, `desc` and `items` - item ids
//!   and counts, alternating, which `0x175b54` keeps for the purchase.
//! - `0x81`, a purchase: `{"phone_no", "idx", "service_type"}` (`0x1afef0`).
//!   `0x17588c` reads `err` and then `items`, the same alternating ids and
//!   counts, and puts each into the inventory (`0x114f9c`).
//! - `0x82`, the 부활스크롤 and dungeon tickets bought from the game itself
//!   (`0x1af920`, `0x1afa44`). `0x174688` reads only `err`, and on zero the
//!   game hands the item over itself.
//!
//! The server is long gone; the shop sat on `네트워크 수신 중입니다` for the
//! catalogue. The catalogue here is a handful of the game's own consumables,
//! by the ids the game counts them by: 부활스크롤 `20110` (`0x19adc8`), the
//! 고대 던전 ticket `20140` (`0x10d470`), the 대전 ticket `20141`
//! (`0x1119f8`) and 강화의 돌 `21000` (`0x10f840`). Every other command - the
//! mail, the arena, the auction - is left unanswered and traced.

use alloc::{format, string::String, vec::Vec};

/// Where the title asks the gateway to carry it.
pub const TARGET: (&str, u16) = ("121.254.169.66", 34010);

const HEAD_LEN: usize = 16;

const CATALOGUE: u8 = 0x80;
const PURCHASE: u8 = 0x81;
const GAME_PURCHASE: u8 = 0x82;

/// One of the shop's products: its number, name, price, description and the
/// items it holds, as `(id, count)`. The text is the title's own EUC-KR.
struct Product {
    idx: u32,
    name: &'static str,
    price: u32,
    desc: &'static str,
    items: &'static [(u32, u32)],
}

const REVIVE_SCROLL: u32 = 20110;
const ANCIENT_DUNGEON_TICKET: u32 = 20140;
const ARENA_TICKET: u32 = 20141;
const ENHANCEMENT_STONE: u32 = 21000;

const PRODUCTS: [Product; 4] = [
    Product {
        idx: 1,
        name: "부활스크롤 5개",
        price: 500,
        desc: "쓰러진 자리에서 바로 부활합니다.",
        items: &[(REVIVE_SCROLL, 5)],
    },
    Product {
        idx: 2,
        name: "강화의 돌 10개",
        price: 1000,
        desc: "장비 강화에 쓰는 돌입니다.",
        items: &[(ENHANCEMENT_STONE, 10)],
    },
    Product {
        idx: 3,
        name: "고대 던전 입장권 3장",
        price: 500,
        desc: "고대 던전에 들어갈 수 있습니다.",
        items: &[(ANCIENT_DUNGEON_TICKET, 3)],
    },
    Product {
        idx: 4,
        name: "대전 입장권 3장",
        price: 500,
        desc: "레더 대전에 들어갈 수 있습니다.",
        items: &[(ARENA_TICKET, 3)],
    },
];

/// The answer to the title's request, for the commands the shop speaks.
pub fn answer(data: &[u8]) -> Option<Vec<u8>> {
    let length = u16::from_le_bytes([*data.first()?, *data.get(1)?]) as usize;
    if data.len() < HEAD_LEN || length != data.len() {
        tracing::info!("crimsonheart: no frame in {} bytes {:02x?}", data.len(), data);
        return None;
    }
    let command = data[3];
    let body = &data[HEAD_LEN..];
    let request = String::from_utf8_lossy(body.split(|&x| x == 0).next().unwrap_or_default());

    let json = match command {
        CATALOGUE => {
            tracing::info!("crimsonheart: the shop's catalogue");
            catalogue()
        }
        PURCHASE => {
            let idx = number_field(&request, "idx");
            let Some(product) = PRODUCTS.iter().find(|product| Some(product.idx) == idx) else {
                tracing::warn!("crimsonheart: a purchase of no product: {request}");
                return Some(frame(data, String::from("{\"err\":1,\"msg\":\"\"}")));
            };
            tracing::info!("crimsonheart: product {} bought", product.idx);
            format!("{{\"err\":0,\"items\":{}}}", items(product.items))
        }
        GAME_PURCHASE => {
            tracing::info!("crimsonheart: a game item bought: {request}");
            String::from("{\"err\":0}")
        }
        _ => {
            tracing::info!("crimsonheart: no answer for command {command:#04x}: {request}");
            return None;
        }
    };

    Some(frame(data, json))
}

fn catalogue() -> String {
    let products = PRODUCTS
        .iter()
        .map(|product| {
            format!(
                "{{\"idx\":{},\"name\":\"{}\",\"price\":{},\"desc\":\"{}\",\"items\":{}}}",
                product.idx,
                product.name,
                product.price,
                product.desc,
                items(product.items)
            )
        })
        .collect::<Vec<_>>()
        .join(",");

    format!("{{\"err\":0,\"product\":[{products}]}}")
}

/// Item ids and counts, alternating, as the title reads them.
fn items(items: &[(u32, u32)]) -> String {
    let flat = items.iter().map(|(id, count)| format!("{id},{count}")).collect::<Vec<_>>().join(",");

    format!("[{flat}]")
}

/// The whole number `"key":` names in `json`, which is the title's own and
/// so written without spaces.
fn number_field(json: &str, key: &str) -> Option<u32> {
    let start = json.find(&format!("\"{key}\":"))? + key.len() + 3;
    let digits: String = json[start..].chars().take_while(char::is_ascii_digit).collect();

    digits.parse().ok()
}

/// The answer under the request's head, with `json` in the title's EUC-KR and
/// NUL-terminated.
fn frame(request: &[u8], json: String) -> Vec<u8> {
    let (body, _, _) = encoding_rs::EUC_KR.encode(&json);

    let mut frame = Vec::with_capacity(HEAD_LEN + body.len() + 1);
    frame.extend_from_slice(&((HEAD_LEN + body.len() + 1) as u16).to_le_bytes());
    frame.extend_from_slice(&request[2..HEAD_LEN]);
    frame.extend_from_slice(&body);
    frame.push(0);

    frame
}

#[cfg(test)]
mod tests {
    use alloc::{string::String, vec::Vec};

    use super::answer;

    fn request(command: u8, json: &str) -> Vec<u8> {
        let mut frame = Vec::new();
        frame.extend_from_slice(&((16 + json.len() + 1) as u16).to_le_bytes());
        frame.extend_from_slice(&[1, command, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0, 0, 0]);
        frame.extend_from_slice(json.as_bytes());
        frame.push(0);
        frame
    }

    fn json_of(answer: &[u8]) -> String {
        let (text, _, _) = encoding_rs::EUC_KR.decode(&answer[16..answer.len() - 1]);
        text.into_owned()
    }

    /// The catalogue request off the device log, byte for byte.
    #[test]
    fn the_catalogue_is_answered_under_its_own_command() {
        let logged = [
            0x34, 0x00, 0x01, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0, 0, 0, b'{', b'"', b'p', b'h', b'o', b'n', b'e', b'_', b'n', b'o', b'"', b':',
            b'"', b'0', b'1', b'0', b'0', b'0', b'0', b'0', b'0', b'0', b'0', b'0', b'"', b',', b'"', b't', b'y', b'p', b'e', b'"', b':', b'0', b'}',
            0,
        ];

        let reply = answer(&logged).unwrap();

        assert_eq!(u16::from_le_bytes([reply[0], reply[1]]) as usize, reply.len());
        assert_eq!(&reply[2..16], &logged[2..16]);
        assert_eq!(*reply.last().unwrap(), 0);
        let json = json_of(&reply);
        assert!(
            json.starts_with("{\"err\":0,\"product\":[{\"idx\":1,\"name\":\"부활스크롤 5개\""),
            "{json}"
        );
        assert!(json.contains("\"items\":[20110,5]"), "{json}");
    }

    #[test]
    fn a_purchase_hands_over_the_products_items() {
        let reply = answer(&request(0x81, "{\"phone_no\":\"01000000000\",\"idx\":2,\"service_type\":\"\"}")).unwrap();

        assert_eq!(reply[3], 0x81);
        assert_eq!(json_of(&reply), "{\"err\":0,\"items\":[21000,10]}");
    }

    #[test]
    fn a_purchase_of_no_product_is_refused() {
        let reply = answer(&request(0x81, "{\"phone_no\":\"01000000000\",\"idx\":99,\"service_type\":\"\"}")).unwrap();

        assert!(json_of(&reply).starts_with("{\"err\":1"));
    }

    #[test]
    fn the_games_own_purchases_are_granted() {
        let reply = answer(&request(
            0x82,
            "{\"phone_no\":\"01000000000\",\"service_type\":\"\",\"price\":100,\"item_idx\":9999}",
        ))
        .unwrap();

        assert_eq!(reply[3], 0x82);
        assert_eq!(json_of(&reply), "{\"err\":0}");
    }

    #[test]
    fn other_commands_and_cut_frames_are_left_alone() {
        assert!(answer(&request(0x90, "{}")).is_none());
        assert!(answer(&[0x18, 0x00, 0xff, 0x01]).is_none());
        let mut cut = request(0x80, "{}");
        cut.pop();
        assert!(answer(&cut).is_none());
    }
}
