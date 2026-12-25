//! 整帧冗余用的纠删码：GF(2^8) 上的里德-所罗门码，系数取柯西矩阵。
//!
//! 一块里有若干数据包和冗余包，收到几个冗余包就能补几个缺的数据包，不管缺在哪里。
//! 一块最多 [`MAX_BLOCK`] 个包，大帧拆成几块，包按序号轮流分给各块：
//! 一串连续丢包会摊到所有块上，各块的大小最多差 1，两端只凭包数就能算出同样的布局。

use std::sync::LazyLock;

/// 一块里数据包加冗余包的上限，由 GF(2^8) 的元素个数决定。
const MAX_BLOCK: usize = 255;

/// 指数表多存一遍，两个对数相加后不用取模。
static TABLES: LazyLock<([u8; 512], [u8; 256])> = LazyLock::new(|| {
    let (mut exp, mut log, mut x) = ([0u8; 512], [0u8; 256], 1u16);
    for i in 0..255 {
        exp[i] = x as u8;
        exp[i + 255] = x as u8;
        log[usize::from(x)] = i as u8;
        x <<= 1;
        if x & 0x100 != 0 {
            x ^= 0x11d;
        }
    }
    (exp, log)
});

fn mul(a: u8, b: u8) -> u8 {
    if a == 0 || b == 0 {
        return 0;
    }
    let (exp, log) = &*TABLES;
    exp[usize::from(log[usize::from(a)]) + usize::from(log[usize::from(b)])]
}

/// `a` 不能是 0。
fn inverse(a: u8) -> u8 {
    let (exp, log) = &*TABLES;
    exp[255 - usize::from(log[usize::from(a)])]
}

/// 块内第 `parity` 个冗余包里第 `data` 个数据包的系数。两者之和小于 [`MAX_BLOCK`]，所以不会取 0 的倒数。
fn weight(parity: usize, data: usize) -> u8 {
    inverse((MAX_BLOCK - parity) as u8 ^ data as u8)
}

/// `into ^= from * k`。按位拆开算而不查表，编译器能自动向量化，各平台都不用单独写。
fn add_scaled(into: &mut [u8], from: &[u8], k: u8) {
    let parts: [u8; 8] = std::array::from_fn(|bit| mul(k, 1 << bit));
    for (dst, &src) in into.iter_mut().zip(from) {
        let mut sum = 0;
        for (bit, part) in parts.iter().enumerate() {
            sum ^= if src & (1 << bit) != 0 { *part } else { 0 };
        }
        *dst ^= sum;
    }
}

/// 一帧拆成几块。
pub(crate) fn block_count(data: usize, parity: usize) -> usize {
    let mut blocks = (data + parity).div_ceil(MAX_BLOCK).max(1);
    while data.div_ceil(blocks) + parity.div_ceil(blocks) > MAX_BLOCK {
        blocks += 1;
    }
    blocks
}

/// 算出块内第 `parity` 个冗余包的内容，以及一起编码的长度字段（最后一个数据包较短，要靠它还原）。
pub(crate) fn encode<'a>(shards: impl Iterator<Item = &'a [u8]>, parity: usize, len: usize) -> (Vec<u8>, u16) {
    let mut out = vec![0; len];
    let mut out_len = [0; 2];
    for (i, shard) in shards.enumerate() {
        let k = weight(parity, i);
        add_scaled(&mut out, shard, k);
        add_scaled(&mut out_len, &(shard.len() as u16).to_be_bytes(), k);
    }
    (out, u16::from_be_bytes(out_len))
}

/// 块内收到的一个冗余包。
pub(crate) struct Parity<'a> {
    pub index: usize,
    pub payload: &'a [u8],
    pub coded_len: u16,
}

/// 补出块里所有缺的数据包，返回（块内序号，内容）。冗余包不够或内容自相矛盾时返回 `None`。
pub(crate) fn decode(shards: &[Option<&[u8]>], parities: &[Parity]) -> Option<Vec<(usize, Vec<u8>)>> {
    let missing: Vec<usize> = (0..shards.len()).filter(|&i| shards[i].is_none()).collect();
    let parities = parities.get(..missing.len())?;
    let len = parities.first()?.payload.len();
    if parities.iter().any(|p| p.payload.len() != len) || shards.iter().flatten().any(|s| s.len() > len) {
        return None;
    }
    // 每行：各个缺包的系数，和从冗余包里减去已收到的数据包后剩下的内容（末尾两字节是长度）
    let mut rows: Vec<(Vec<u8>, Vec<u8>)> = parities
        .iter()
        .map(|parity| {
            let mut rest = Vec::with_capacity(len + 2);
            rest.extend_from_slice(parity.payload);
            rest.extend_from_slice(&parity.coded_len.to_be_bytes());
            for (i, shard) in shards.iter().enumerate() {
                if let Some(shard) = shard {
                    let k = weight(parity.index, i);
                    add_scaled(&mut rest[..len], shard, k);
                    add_scaled(&mut rest[len..], &(shard.len() as u16).to_be_bytes(), k);
                }
            }
            (missing.iter().map(|&i| weight(parity.index, i)).collect(), rest)
        })
        .collect();
    // 高斯消元。柯西矩阵的任意子方阵都可逆，对角线上不会出现 0
    for col in 0..rows.len() {
        let mut pivot = std::mem::take(&mut rows[col]);
        if pivot.0[col] == 0 {
            return None;
        }
        // (k + 1) 倍加到自己身上，正好变成 k 倍
        let k = inverse(pivot.0[col]) ^ 1;
        let copy = pivot.clone();
        add_scaled(&mut pivot.0, &copy.0, k);
        add_scaled(&mut pivot.1, &copy.1, k);
        for (row, (weights, rest)) in rows.iter_mut().enumerate() {
            if row != col {
                let k = weights[col];
                add_scaled(weights, &pivot.0, k);
                add_scaled(rest, &pivot.1, k);
            }
        }
        rows[col] = pivot;
    }
    missing
        .into_iter()
        .zip(rows)
        .map(|(i, (_, mut rest))| {
            let shard_len = usize::from(u16::from_be_bytes([rest[len], rest[len + 1]]));
            if shard_len > len {
                return None;
            }
            rest.truncate(shard_len);
            Some((i, rest))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(count: usize, tail: usize) -> Vec<Vec<u8>> {
        (0..count)
            .map(|i| (0..if i + 1 == count { tail } else { 1200 }).map(|b| (b * 31 + i * 7 + b * i) as u8).collect())
            .collect()
    }

    #[test]
    fn repairs_any_losses_up_to_the_parity_count() {
        let data = sample(21, 77);
        let parity: Vec<_> = (0..7).map(|p| encode(data.iter().map(|d| &d[..]), p, 1200)).collect();
        for start in 0..21 {
            for step in 1..=3 {
                let lost: Vec<usize> = (0..5).map(|i| (start + i * step) % 21).collect();
                let got: Vec<Option<&[u8]>> = (0..21).map(|i| (!lost.contains(&i)).then_some(&data[i][..])).collect();
                // 冗余包自己也丢了两个
                let have = |n: usize| -> Vec<Parity> {
                    (2..2 + n).map(|p| Parity { index: p, payload: &parity[p].0, coded_len: parity[p].1 }).collect()
                };
                let repaired = decode(&got, &have(5)).unwrap();
                assert_eq!(repaired.len(), 5);
                for (i, body) in repaired {
                    assert_eq!(body, data[i]);
                }
                assert!(decode(&got, &have(4)).is_none());
            }
        }
    }

    #[test]
    fn largest_block_survives_losing_every_packet_it_can() {
        let data = sample(170, 1);
        let parity: Vec<_> = (0..85).map(|p| encode(data.iter().map(|d| &d[..]), p, 1200)).collect();
        let got: Vec<Option<&[u8]>> = (0..170).map(|i| (i % 2 == 0).then_some(&data[i][..])).collect();
        let have: Vec<Parity> =
            parity.iter().enumerate().map(|(index, (payload, len))| Parity { index, payload, coded_len: *len }).collect();
        let repaired = decode(&got, &have).unwrap();
        assert_eq!(repaired.len(), 85);
        assert!(repaired.iter().all(|(i, body)| *body == data[*i]));
    }

    #[test]
    fn blocks_never_exceed_the_field() {
        for data in 1..=8192usize {
            for group in [1, 2, 3, 5, 8, 16] {
                let parity = data.div_ceil(group);
                let blocks = block_count(data, parity);
                assert!(data.div_ceil(blocks) + parity.div_ceil(blocks) <= MAX_BLOCK);
                // 每块至少有一个冗余包，不然那一块丢了就没得补
                assert!(blocks <= parity, "{data} {group}");
            }
        }
    }

    #[test]
    fn inconsistent_packets_are_rejected() {
        let long = [0u8; 20];
        let parity = |payload| Parity { index: 0, payload, coded_len: 9 };
        assert!(decode(&[None, Some(&long[..])], &[parity(&long[..10])]).is_none());
        assert!(decode(&[None], &[Parity { index: 0, payload: &long, coded_len: u16::MAX }]).is_none());
        assert!(decode(&[Some(&long[..])], &[parity(&long[..])]).is_none());
    }

    /// 只用来量速度：`cargo test --release -p stream-proto erasure -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn speed() {
        for (name, data, parity) in [("4K144 普通帧", 66, 33), ("4K 关键帧单块", 226, 29), ("最大块", 170, 85)] {
            let shards = sample(data, 1200);
            let at = std::time::Instant::now();
            let coded: Vec<_> = (0..parity).map(|p| encode(shards.iter().map(|d| &d[..]), p, 1200)).collect();
            let encoded = at.elapsed();
            for lost in [2, parity] {
                let got: Vec<Option<&[u8]>> = shards.iter().enumerate().map(|(i, s)| (i >= lost).then_some(&s[..])).collect();
                let have: Vec<Parity> =
                    coded.iter().enumerate().map(|(index, (payload, len))| Parity { index, payload, coded_len: *len }).collect();
                let at = std::time::Instant::now();
                assert_eq!(decode(&got, &have).unwrap().len(), lost);
                println!("{name} {data}+{parity}：编码 {encoded:?}，补 {lost} 个 {:?}", at.elapsed());
            }
            let bytes = (data * parity * 1200) as f64;
            println!("  编码速度 {:.1} GB/s", bytes / encoded.as_secs_f64() / 1e9);
        }
    }
}
