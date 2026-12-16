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
//! catalogue. The catalogue here is [`PRODUCTS`], 64 of the game's own items
//! across its three tabs. Every other command - the
//! mail, the arena, the auction - is left unanswered and traced.

use alloc::{format, string::String, vec::Vec};

/// Where the title asks the gateway to carry it.
pub const TARGET: (&str, u16) = ("121.254.169.66", 34010);

const HEAD_LEN: usize = 16;

const CATALOGUE: u8 = 0x80;
const PURCHASE: u8 = 0x81;
const GAME_PURCHASE: u8 = 0x82;

/// One of the shop's products: the tab it is listed under, its number, name,
/// price and description, and the item it hands over and how many.
struct Product {
    category: u32,
    idx: u32,
    name: &'static str,
    price: u32,
    desc: &'static str,
    item: u32,
    count: u32,
}

/// What the shop sells, tab by tab: `0` 소비, `1` 장비, `2` 편의 - the
/// `type` the catalogue request carries, which `0x18a8b8` names the same way.
///
/// The server's own list is gone with it. This one is the game's own items:
/// every item `table_item.csv` marks as sold for money (its columns 27 and 28,
/// `16` and `2`) - the 부활 스크롤, the tickets, the boxes and equipment
/// sets, the resets, 오토 루팅, 가방확장 and the 비급 - and the potions and
/// enhancement materials, in bundles. Names and descriptions are the game's,
/// from `table_item.csv` and `lang.csv`; prices are in 원 and only shown.
/// A tab holds at most 24: `0x175d04` makes room for that many and writes
/// past them unchecked.
const PRODUCTS: [Product; 64] = [
    Product {
        category: 0,
        idx: 1,
        name: "치유물약(대) 10개",
        price: 800,
        desc: "HP를 1200 만큼 회복시켜 줍니다.",
        item: 20002,
        count: 10,
    },
    Product {
        category: 0,
        idx: 2,
        name: "치유물약S(대) 10개",
        price: 1000,
        desc: "HP를 1500 만큼 회복시켜 줍니다.",
        item: 20005,
        count: 10,
    },
    Product {
        category: 0,
        idx: 3,
        name: "레전드포션(H) 10개",
        price: 1500,
        desc: "HP를 2000 만큼 회복시켜 줍니다.",
        item: 20006,
        count: 10,
    },
    Product {
        category: 0,
        idx: 4,
        name: "기력물약(대) 10개",
        price: 800,
        desc: "SP를 200 만큼 회복시켜 줍니다.",
        item: 20012,
        count: 10,
    },
    Product {
        category: 0,
        idx: 5,
        name: "기력물약S(대) 10개",
        price: 1000,
        desc: "SP를 225 만큼 회복시켜 줍니다.",
        item: 20015,
        count: 10,
    },
    Product {
        category: 0,
        idx: 6,
        name: "레전드포션(S) 10개",
        price: 1500,
        desc: "SP를 250 만큼 회복시켜 줍니다.",
        item: 20016,
        count: 10,
    },
    Product {
        category: 0,
        idx: 7,
        name: "활력물약(대) 10개",
        price: 800,
        desc: "HP를 700, SP를 150 만큼 회복시켜 줍니다.",
        item: 20022,
        count: 10,
    },
    Product {
        category: 0,
        idx: 8,
        name: "활력물약S(대) 10개",
        price: 1000,
        desc: "HP를 900, SP를 180 만큼 회복시켜 줍니다.",
        item: 20025,
        count: 10,
    },
    Product {
        category: 0,
        idx: 9,
        name: "레전드포션(A) 10개",
        price: 1500,
        desc: "HP를 1200, SP를 230 만큼 회복시켜 줍니다.",
        item: 20026,
        count: 10,
    },
    Product {
        category: 0,
        idx: 10,
        name: "나노포션(대) 10개",
        price: 1000,
        desc: "HP를 800, SP를 200 만큼 회복시켜 줍니다.",
        item: 20032,
        count: 10,
    },
    Product {
        category: 0,
        idx: 11,
        name: "저스트포션(대) 10개",
        price: 1000,
        desc: "HP를 800, SP를 200 만큼 회복시켜 줍니다.",
        item: 20042,
        count: 10,
    },
    Product {
        category: 0,
        idx: 12,
        name: "완전 치료약 5개",
        price: 1000,
        desc: "HP와 SP를 모두 회복시켜줍니다.",
        item: 20135,
        count: 5,
    },
    Product {
        category: 0,
        idx: 13,
        name: "부활 스크롤",
        price: 300,
        desc: "메인 캐릭터가 전투 불능이 되었을 때, 부활 시킬 수 있습니다.",
        item: 20110,
        count: 1,
    },
    Product {
        category: 0,
        idx: 14,
        name: "부활 스크롤 5개",
        price: 1000,
        desc: "메인 캐릭터가 전투 불능이 되었을 때, 부활 시킬 수 있습니다.",
        item: 20110,
        count: 5,
    },
    Product {
        category: 0,
        idx: 15,
        name: "부활 스크롤 10개",
        price: 1800,
        desc: "메인 캐릭터가 전투 불능이 되었을 때, 부활 시킬 수 있습니다.",
        item: 20110,
        count: 10,
    },
    Product {
        category: 0,
        idx: 16,
        name: "귀환 스크롤 10개",
        price: 500,
        desc: "최근 들렸던 마을로 귀환합니다.",
        item: 20100,
        count: 10,
    },
    Product {
        category: 0,
        idx: 17,
        name: "마을왕복 스크롤 5개",
        price: 1000,
        desc: "최근 들렸던 마을과 연결되는 왕복 포탈을 생성시킵니다.",
        item: 20101,
        count: 5,
    },
    Product {
        category: 0,
        idx: 18,
        name: "강화의 돌 10개",
        price: 500,
        desc: "장비 강화에 사용됩니다.",
        item: 21000,
        count: 10,
    },
    Product {
        category: 0,
        idx: 19,
        name: "강화의 돌 30개",
        price: 1200,
        desc: "장비 강화에 사용됩니다.",
        item: 21000,
        count: 30,
    },
    Product {
        category: 0,
        idx: 20,
        name: "강화 보조 원석 5개",
        price: 1000,
        desc: "제조 성공률을 조금 높여줍니다.",
        item: 22360,
        count: 5,
    },
    Product {
        category: 0,
        idx: 21,
        name: "상급 강화 원석 5개",
        price: 2000,
        desc: "제조 성공률을 많이 높여줍니다.",
        item: 22361,
        count: 5,
    },
    Product {
        category: 0,
        idx: 22,
        name: "수호의 부적 3개",
        price: 1500,
        desc: "강화 실패 시 장비 파괴 확률을 낮추어 줍니다.",
        item: 22370,
        count: 3,
    },
    Product {
        category: 0,
        idx: 23,
        name: "기원의 부적 3개",
        price: 1500,
        desc: "강화 실패 시 장비가 파괴되지 않도록 합니다.",
        item: 22371,
        count: 3,
    },
    Product {
        category: 0,
        idx: 24,
        name: "현자의 돌",
        price: 2000,
        desc: "강화 확률을 높여주거나, 제조 시 S 등급이 나오게 해줍니다.",
        item: 20150,
        count: 1,
    },
    Product {
        category: 1,
        idx: 101,
        name: "랜덤장비 상자",
        price: 500,
        desc: "메인캐릭터의 레벨 대의 장비를 랜덤하게 획득합니다.",
        item: 20170,
        count: 1,
    },
    Product {
        category: 1,
        idx: 102,
        name: "랜덤장비 상자 5개",
        price: 2000,
        desc: "메인캐릭터의 레벨 대의 장비를 랜덤하게 획득합니다.",
        item: 20170,
        count: 5,
    },
    Product {
        category: 1,
        idx: 103,
        name: "랜덤장비 상자 10개",
        price: 3500,
        desc: "메인캐릭터의 레벨 대의 장비를 랜덤하게 획득합니다.",
        item: 20170,
        count: 10,
    },
    Product {
        category: 1,
        idx: 104,
        name: "교육생장비 세트",
        price: 2000,
        desc: "무기, 상의, 투구의 에픽 장비를 1개씩 획득합니다. (10~20레벨)",
        item: 20171,
        count: 1,
    },
    Product {
        category: 1,
        idx: 105,
        name: "숙련자장비 세트",
        price: 3000,
        desc: "무기, 상의, 투구의 에픽 장비를 1개씩 획득합니다. (30~50레벨)",
        item: 20172,
        count: 1,
    },
    Product {
        category: 1,
        idx: 106,
        name: "명인장비 세트",
        price: 4000,
        desc: "무기, 상의, 투구의 에픽 장비를 1개씩 획득합니다. (60~79레벨)",
        item: 20173,
        count: 1,
    },
    Product {
        category: 1,
        idx: 107,
        name: "장비강화 세트",
        price: 3000,
        desc: "강화에 필요한 아이템을 습득합니다.",
        item: 20192,
        count: 1,
    },
    Product {
        category: 1,
        idx: 108,
        name: "장비강화 세트 3개",
        price: 8000,
        desc: "강화에 필요한 아이템을 습득합니다.",
        item: 20192,
        count: 3,
    },
    Product {
        category: 1,
        idx: 109,
        name: "카드 상자",
        price: 300,
        desc: "모든 몬스터 카드 중 1장을 랜덤으로 획득합니다.",
        item: 20160,
        count: 1,
    },
    Product {
        category: 1,
        idx: 110,
        name: "카드 상자 5개",
        price: 1200,
        desc: "모든 몬스터 카드 중 1장을 랜덤으로 획득합니다.",
        item: 20160,
        count: 5,
    },
    Product {
        category: 1,
        idx: 111,
        name: "카드 상자 10개",
        price: 2000,
        desc: "모든 몬스터 카드 중 1장을 랜덤으로 획득합니다.",
        item: 20160,
        count: 10,
    },
    Product {
        category: 1,
        idx: 112,
        name: "상급 카드 상자",
        price: 500,
        desc: "레어 이상의 몬스터 카드 중 1장을 랜덤으로 획득합니다.",
        item: 20161,
        count: 1,
    },
    Product {
        category: 1,
        idx: 113,
        name: "상급 카드 상자 5개",
        price: 2000,
        desc: "레어 이상의 몬스터 카드 중 1장을 랜덤으로 획득합니다.",
        item: 20161,
        count: 5,
    },
    Product {
        category: 1,
        idx: 114,
        name: "상급 카드 상자 10개",
        price: 3500,
        desc: "레어 이상의 몬스터 카드 중 1장을 랜덤으로 획득합니다.",
        item: 20161,
        count: 10,
    },
    Product {
        category: 1,
        idx: 115,
        name: "마법의 상자",
        price: 500,
        desc: "랜덤으로 유료 아이템 또는 골드를 획득할 수 있습니다.",
        item: 20115,
        count: 1,
    },
    Product {
        category: 1,
        idx: 116,
        name: "마법의 상자 5개",
        price: 2000,
        desc: "랜덤으로 유료 아이템 또는 골드를 획득할 수 있습니다.",
        item: 20115,
        count: 5,
    },
    Product {
        category: 2,
        idx: 201,
        name: "스탯 초기화",
        price: 1000,
        desc: "캐릭터의 스탯 포인트를 초기화 시킵니다.",
        item: 20120,
        count: 1,
    },
    Product {
        category: 2,
        idx: 202,
        name: "스탯 초기화 3개",
        price: 2500,
        desc: "캐릭터의 스탯 포인트를 초기화 시킵니다.",
        item: 20120,
        count: 3,
    },
    Product {
        category: 2,
        idx: 203,
        name: "스킬 초기화",
        price: 1000,
        desc: "캐릭터의 스킬 포인트를 초기화 시킵니다.",
        item: 20130,
        count: 1,
    },
    Product {
        category: 2,
        idx: 204,
        name: "초기화 세트",
        price: 1500,
        desc: "스킬 초기화 아이템과 스탯 초기화 아이템을 습득합니다.",
        item: 20190,
        count: 1,
    },
    Product {
        category: 2,
        idx: 205,
        name: "던전 입장권 3개",
        price: 500,
        desc: "넷 고대 던전을 1회 이용할 수 있습니다.",
        item: 20140,
        count: 3,
    },
    Product {
        category: 2,
        idx: 206,
        name: "던전 입장권 10개",
        price: 1500,
        desc: "넷 고대 던전을 1회 이용할 수 있습니다.",
        item: 20140,
        count: 10,
    },
    Product {
        category: 2,
        idx: 207,
        name: "레더 입장권 3개",
        price: 500,
        desc: "레더 대전을 1회 더 이용 할 수 있습니다.",
        item: 20141,
        count: 3,
    },
    Product {
        category: 2,
        idx: 208,
        name: "레더 입장권 10개",
        price: 1500,
        desc: "레더 대전을 1회 더 이용 할 수 있습니다.",
        item: 20141,
        count: 10,
    },
    Product {
        category: 2,
        idx: 209,
        name: "카드회수 스크롤",
        price: 1000,
        desc: "장비에 장착된 카드를 분리해 냅니다.",
        item: 20162,
        count: 1,
    },
    Product {
        category: 2,
        idx: 210,
        name: "오토 루팅",
        price: 2000,
        desc: "쓰러뜨린 적이 Drop하는 아이템을 자동으로 습득합니다.",
        item: 20180,
        count: 1,
    },
    Product {
        category: 2,
        idx: 211,
        name: "가방확장 스크롤",
        price: 2000,
        desc: "최대 인벤토리를 32칸 확장합니다. (최대 4회)",
        item: 20181,
        count: 1,
    },
    Product {
        category: 2,
        idx: 212,
        name: "가방확장 스크롤 3개",
        price: 5000,
        desc: "최대 인벤토리를 32칸 확장합니다. (최대 4회)",
        item: 20181,
        count: 3,
    },
    Product {
        category: 2,
        idx: 213,
        name: "여행자 세트",
        price: 3000,
        desc: "초보 여행자가 필요한 아이템을 습득합니다.",
        item: 20191,
        count: 1,
    },
    Product {
        category: 2,
        idx: 214,
        name: "던전마스터 비급",
        price: 1000,
        desc: "사용 시 던전마스터의 칭호를 획득합니다.",
        item: 20200,
        count: 1,
    },
    Product {
        category: 2,
        idx: 215,
        name: "리듬스타의 비급",
        price: 1000,
        desc: "사용 시 리듬스타의 칭호를 획득합니다.",
        item: 20201,
        count: 1,
    },
    Product {
        category: 2,
        idx: 216,
        name: "라켓스타의 비급",
        price: 1000,
        desc: "사용 시 라켓스타의 칭호를 획득합니다.",
        item: 20202,
        count: 1,
    },
    Product {
        category: 2,
        idx: 217,
        name: "파티천국의 비급",
        price: 1000,
        desc: "사용 시 파티천국의 칭호를 획득합니다.",
        item: 20203,
        count: 1,
    },
    Product {
        category: 2,
        idx: 218,
        name: "열강맞고의 비급",
        price: 1000,
        desc: "사용 시 열강맞고의 칭호를 획득합니다.",
        item: 20204,
        count: 1,
    },
    Product {
        category: 2,
        idx: 219,
        name: "종횡천하의 비급",
        price: 1000,
        desc: "사용 시 종횡천하의 칭호를 획득합니다.",
        item: 20205,
        count: 1,
    },
    Product {
        category: 2,
        idx: 220,
        name: "EOS의 비급",
        price: 1000,
        desc: "사용 시 EOS의 칭호를 획득합니다.",
        item: 20206,
        count: 1,
    },
    Product {
        category: 2,
        idx: 221,
        name: "이터널스타 비급",
        price: 1000,
        desc: "사용 시 이터널스타의 칭호를 획득합니다.",
        item: 20207,
        count: 1,
    },
    Product {
        category: 2,
        idx: 222,
        name: "WBW의 비급",
        price: 1000,
        desc: "사용 시 WBW의 칭호를 획득합니다.",
        item: 20208,
        count: 1,
    },
    Product {
        category: 2,
        idx: 223,
        name: "바르키스의 비급",
        price: 1000,
        desc: "사용 시 바르키스의 칭호를 획득합니다.",
        item: 20209,
        count: 1,
    },
    Product {
        category: 2,
        idx: 224,
        name: "스트라이커 비급",
        price: 1000,
        desc: "사용 시 스트라이커의 칭호를 획득합니다.",
        item: 20210,
        count: 1,
    },
];

/// How many products `0x175d04` has room for.
const TAB_CAPACITY: usize = 24;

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
            let category = number_field(&request, "type").unwrap_or(0);
            tracing::info!("crimsonheart: the shop's catalogue, tab {category}");
            catalogue(category)
        }
        PURCHASE => {
            let idx = number_field(&request, "idx");
            let Some(product) = PRODUCTS.iter().find(|product| Some(product.idx) == idx) else {
                tracing::warn!("crimsonheart: a purchase of no product: {request}");
                return Some(frame(data, String::from("{\"err\":1,\"msg\":\"\"}")));
            };
            tracing::info!("crimsonheart: product {} bought", product.idx);
            format!("{{\"err\":0,\"items\":{}}}", items(product))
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

fn catalogue(category: u32) -> String {
    let products = PRODUCTS
        .iter()
        .filter(|product| product.category == category)
        .take(TAB_CAPACITY)
        .map(|product| {
            format!(
                "{{\"idx\":{},\"name\":\"{}\",\"price\":{},\"desc\":\"{}\",\"items\":{}}}",
                product.idx,
                product.name,
                product.price,
                product.desc,
                items(product)
            )
        })
        .collect::<Vec<_>>()
        .join(",");

    format!("{{\"err\":0,\"product\":[{products}]}}")
}

/// The product's item id and count, as the alternating list the title reads.
fn items(product: &Product) -> String {
    format!("[{},{}]", product.item, product.count)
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
            json.starts_with("{\"err\":0,\"product\":[{\"idx\":1,\"name\":\"치유물약(대) 10개\""),
            "{json}"
        );
        assert!(json.contains("\"items\":[20110,5]"), "the 소비 tab holds the revive scrolls: {json}");
        assert_eq!(json.matches("\"idx\":").count(), 24);
    }

    #[test]
    fn each_tab_lists_its_own_products_within_the_titles_room() {
        for (tab, expected, sample) in [(0, 24, "[20002,10]"), (1, 16, "[20173,1]"), (2, 24, "[20210,1]")] {
            let reply = answer(&request(0x80, &alloc::format!("{{\"phone_no\":\"01000000000\",\"type\":{tab}}}"))).unwrap();
            let json = json_of(&reply);

            assert_eq!(json.matches("\"idx\":").count(), expected, "tab {tab}");
            assert!(json.contains(sample), "tab {tab}: {json}");
        }
        assert_eq!(super::PRODUCTS.len(), 64);
    }

    #[test]
    fn every_name_and_description_fits_its_field_and_every_product_is_unique() {
        for product in &super::PRODUCTS {
            assert!(encoding_rs::EUC_KR.encode(product.name).0.len() < 0x40, "{}", product.name);
            assert!(encoding_rs::EUC_KR.encode(product.desc).0.len() < 0x80, "{}", product.desc);
            assert!(!product.name.contains('"') && !product.desc.contains('"'));
            assert_eq!(super::PRODUCTS.iter().filter(|other| other.idx == product.idx).count(), 1);
        }
    }

    #[test]
    fn a_purchase_hands_over_the_products_items() {
        let reply = answer(&request(0x81, "{\"phone_no\":\"01000000000\",\"idx\":19,\"service_type\":\"\"}")).unwrap();

        assert_eq!(reply[3], 0x81);
        assert_eq!(json_of(&reply), "{\"err\":0,\"items\":[21000,30]}");
    }

    #[test]
    fn a_purchase_of_no_product_is_refused() {
        let reply = answer(&request(0x81, "{\"phone_no\":\"01000000000\",\"idx\":999,\"service_type\":\"\"}")).unwrap();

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
