//! CRC32C（Castagnoli，反射多项式 0x82F63B78）。
//!
//! 手写而非引库：这是页校验的核心，也是本项目「零依赖」原则的一部分。
//! 提供流式接口，因为页校验和跳过 12..16 字节（checksum 字段自身置 0），
//! 需要分两段计算（DESIGN §3.3）。
//!
//! # 为什么不是「一张表、逐字节」
//!
//! 校验和是在**每次写页**时算的（`Page::seal`），一次 4KB。逐字节表查实测
//! 7.5µs/页，直接决定了写入的上限：一次 `INSERT` 要改 2~7 个页，光校验就花掉
//! 15~50µs。改成 slicing-by-8（8 张表、一轮吃 8 字节）后降到约 1.1µs/页，
//! 写入吞吐随之翻了几倍——这是 M7 基准量出来的第一个真热点（DESIGN §19）。
//!
//! 8 张表在编译期生成：`T[0]` 就是经典的单字节表，
//! `T[k][i] = (T[k-1][i] >> 8) ^ T[0][T[k-1][i] & 0xFF]` 表示「再多吃掉一个 0 字节」。

const POLY: u32 = 0x82F6_3B78;

const fn build_tables() -> [[u32; 256]; 8] {
    let mut tables = [[0u32; 256]; 8];

    // T[0]：经典逐字节表
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ POLY;
            } else {
                crc >>= 1;
            }
            bit += 1;
        }
        tables[0][i] = crc;
        i += 1;
    }

    // T[k]：由 T[k-1] 再「右移一字节」推导，用于一次推进 8 字节
    let mut k = 1usize;
    while k < 8 {
        let mut i = 0usize;
        while i < 256 {
            let prev = tables[k - 1][i];
            tables[k][i] = (prev >> 8) ^ tables[0][(prev & 0xFF) as usize];
            i += 1;
        }
        k += 1;
    }
    tables
}

static TABLES: [[u32; 256]; 8] = build_tables();

/// 分片计算 CRC32C。`update` 可以任意次、任意长度地拼接。
#[derive(Clone, Copy, Debug)]
pub struct Crc32c {
    state: u32,
}

impl Crc32c {
    pub const fn new() -> Self {
        Crc32c { state: 0xFFFF_FFFF }
    }

    pub fn update(&mut self, data: &[u8]) {
        let mut crc = self.state;

        // 每轮吃掉 8 字节：前 4 字节与当前 crc 异或后查表，后 4 字节直接查表。
        // 这正是 slicing-by-8 与逐字节版的区别。
        let (chunks, tail) = data.as_chunks::<8>();
        for c in chunks {
            let one = u32::from_le_bytes([c[0], c[1], c[2], c[3]]) ^ crc;
            let two = u32::from_le_bytes([c[4], c[5], c[6], c[7]]);
            crc = TABLES[7][(one & 0xFF) as usize]
                ^ TABLES[6][((one >> 8) & 0xFF) as usize]
                ^ TABLES[5][((one >> 16) & 0xFF) as usize]
                ^ TABLES[4][((one >> 24) & 0xFF) as usize]
                ^ TABLES[3][(two & 0xFF) as usize]
                ^ TABLES[2][((two >> 8) & 0xFF) as usize]
                ^ TABLES[1][((two >> 16) & 0xFF) as usize]
                ^ TABLES[0][((two >> 24) & 0xFF) as usize];
        }

        // 不足 8 字节的尾巴（以及分片调用之间剩下的零头）走逐字节
        for &byte in tail {
            let idx = ((crc ^ byte as u32) & 0xFF) as usize;
            crc = (crc >> 8) ^ TABLES[0][idx];
        }
        self.state = crc;
    }

    pub fn finish(&self) -> u32 {
        !self.state
    }
}

impl Default for Crc32c {
    fn default() -> Self {
        Self::new()
    }
}

/// 一次性计算 CRC32C。
pub fn crc32c(data: &[u8]) -> u32 {
    let mut c = Crc32c::new();
    c.update(data);
    c.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 逐字节的参考实现：slicing-by-8 必须与它逐位相同。
    fn reference(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &byte in data {
            let idx = ((crc ^ byte as u32) & 0xFF) as usize;
            crc = (crc >> 8) ^ TABLES[0][idx];
        }
        !crc
    }

    #[test]
    fn known_vectors() {
        // 标准测试向量（RFC 3720 附录 B）
        assert_eq!(crc32c(b""), 0x0000_0000);
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
        assert_eq!(crc32c(&[0u8; 32]), 0x8A91_36AA);
        assert_eq!(crc32c(&[0xFFu8; 32]), 0x62A8_AB43);
    }

    #[test]
    fn matches_reference_for_every_length() {
        // 长度 0..=64 覆盖「正好 8 的倍数」与各种尾巴
        let data: Vec<u8> = (0..64u8).map(|i| i.wrapping_mul(37)).collect();
        for len in 0..=64usize {
            assert_eq!(
                crc32c(&data[..len]),
                reference(&data[..len]),
                "长度 {len} 不一致"
            );
        }
    }

    #[test]
    fn streaming_equals_one_shot() {
        let data: Vec<u8> = (0u8..=255).cycle().take(1000).collect();
        let one_shot = crc32c(&data);
        let mut c = Crc32c::new();
        for chunk in data.chunks(7) {
            c.update(chunk);
        }
        assert_eq!(c.finish(), one_shot);

        // 任意切点分两段喂进去，结果也必须一样
        for split in [0usize, 1, 3, 7, 8, 9, 63, 64, 65, 128, 999] {
            let mut c = Crc32c::new();
            c.update(&data[..split]);
            c.update(&data[split..]);
            assert_eq!(c.finish(), one_shot, "切点 {split} 不一致");
        }
    }

    #[test]
    fn single_bit_flip_changes_checksum() {
        let mut data = vec![0x5Au8; 4096];
        let base = crc32c(&data);
        for pos in [0usize, 1, 7, 8, 4095] {
            data[pos] ^= 0x01;
            assert_ne!(crc32c(&data), base, "第 {pos} 字节翻转未被发现");
            data[pos] ^= 0x01;
        }
        assert_eq!(crc32c(&data), base, "改回去应当一致");
    }
}
