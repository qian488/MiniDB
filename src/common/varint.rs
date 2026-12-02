//! LEB128 变长整数，用于 WAL 记录与未来的元数据编码。

/// 编码 `u64` 到缓冲区，返回写入字节数（1..=10）。
pub fn encode_u64(mut value: u64, out: &mut [u8]) -> usize {
    let mut n = 0;
    loop {
        let mut byte = (value & 0x7F) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        out[n] = byte;
        n += 1;
        if value == 0 {
            return n;
        }
        assert!(n < 10, "LEB128 u64 编码不会超过 10 字节");
    }
}

/// 从切片解码，返回 `(值, 消耗字节数)`；遇到截断输入返回 `None`。
pub fn decode_u64(input: &[u8]) -> Option<(u64, usize)> {
    let mut value: u64 = 0;
    let mut shift = 0u32;
    for (i, &byte) in input.iter().enumerate() {
        if i >= 10 {
            return None;
        }
        value |= ((byte & 0x7F) as u64) << shift;
        if byte & 0x80 == 0 {
            return Some((value, i + 1));
        }
        shift += 7;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_boundaries() {
        let cases = [
            0u64,
            1,
            127,
            128,
            129,
            300,
            16_383,
            16_384,
            u32::MAX as u64,
            u64::MAX,
        ];
        let mut buf = [0u8; 16];
        for v in cases {
            let n = encode_u64(v, &mut buf);
            let (decoded, used) = decode_u64(&buf[..n]).expect("decode");
            assert_eq!(decoded, v, "value {v}");
            assert_eq!(used, n, "consumed for {v}");
        }
    }

    #[test]
    fn truncated_input_is_none() {
        let mut buf = [0u8; 16];
        let n = encode_u64(300, &mut buf);
        assert!(decode_u64(&buf[..n - 1]).is_none());
    }
}
