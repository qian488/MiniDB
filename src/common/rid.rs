//! 行标识 RID = (page_id, slot_id)（DESIGN §3.4）。
//!
//! 这是二级索引与堆表之间唯一的锚点：**页内压缩/搬移绝不改变 slot_id**，
//! 否则所有索引条目会指向错误的行。

use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Rid {
    pub page_id: u32,
    pub slot_id: u16,
}

impl Rid {
    pub const fn new(page_id: u32, slot_id: u16) -> Self {
        Rid { page_id, slot_id }
    }

    /// 索引条目中的 6 字节编码（小端，DESIGN §3.7）。
    pub fn encode(&self) -> [u8; 6] {
        let mut out = [0u8; 6];
        out[0..4].copy_from_slice(&self.page_id.to_le_bytes());
        out[4..6].copy_from_slice(&self.slot_id.to_le_bytes());
        out
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < 6 {
            return None;
        }
        Some(Rid {
            page_id: u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
            slot_id: u16::from_le_bytes([bytes[4], bytes[5]]),
        })
    }
}

impl fmt::Display for Rid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "p{}/s{}", self.page_id, self.slot_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_decode_roundtrip() {
        for rid in [
            Rid::new(0, 0),
            Rid::new(1, 1),
            Rid::new(u32::MAX, u16::MAX),
            Rid::new(12345, 678),
        ] {
            let bytes = rid.encode();
            assert_eq!(Rid::decode(&bytes), Some(rid));
        }
    }

    #[test]
    fn short_input_is_none() {
        assert_eq!(Rid::decode(&[0u8; 5]), None);
    }

    #[test]
    fn ordering_is_page_then_slot() {
        let mut v = vec![
            Rid::new(2, 0),
            Rid::new(1, 9),
            Rid::new(1, 2),
            Rid::new(2, 3),
        ];
        v.sort();
        assert_eq!(
            v,
            vec![
                Rid::new(1, 2),
                Rid::new(1, 9),
                Rid::new(2, 0),
                Rid::new(2, 3)
            ]
        );
    }
}
