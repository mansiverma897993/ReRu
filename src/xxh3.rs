// SPDX-License-Identifier: AGPL-3.0-only
//! In-house XXH3-64 implementation from the public xxHash specification.

const PRIME32_1: u32 = 0x9E37_79B1;
const PRIME32_2: u32 = 0x85EB_CA77;
const PRIME32_3: u32 = 0xC2B2_AE3D;

const PRIME64_1: u64 = 0x9E37_79B1_85EB_CA87;
const PRIME64_2: u64 = 0xC2B2_AE3D_27D4_EB4F;
const PRIME64_3: u64 = 0x1656_67B1_9E37_79F9;
const PRIME64_4: u64 = 0x85EB_CA77_C2B2_AE63;
const PRIME64_5: u64 = 0x27D4_EB2F_1656_67C5;

const PRIME_MX1: u64 = 0x1656_6791_9E37_79F9;
const PRIME_MX2: u64 = 0x9FB2_1C65_1E98_DF25;

#[rustfmt::skip]
const DEFAULT_SECRET: [u8; 192] = [
    0xb8, 0xfe, 0x6c, 0x39, 0x23, 0xa4, 0x4b, 0xbe, 0x7c, 0x01, 0x81, 0x2c, 0xf7, 0x21, 0xad, 0x1c,
    0xde, 0xd4, 0x6d, 0xe9, 0x83, 0x90, 0x97, 0xdb, 0x72, 0x40, 0xa4, 0xa4, 0xb7, 0xb3, 0x67, 0x1f,
    0xcb, 0x79, 0xe6, 0x4e, 0xcc, 0xc0, 0xe5, 0x78, 0x82, 0x5a, 0xd0, 0x7d, 0xcc, 0xff, 0x72, 0x21,
    0xb8, 0x08, 0x46, 0x74, 0xf7, 0x43, 0x24, 0x8e, 0xe0, 0x35, 0x90, 0xe6, 0x81, 0x3a, 0x26, 0x4c,
    0x3c, 0x28, 0x52, 0xbb, 0x91, 0xc3, 0x00, 0xcb, 0x88, 0xd0, 0x65, 0x8b, 0x1b, 0x53, 0x2e, 0xa3,
    0x71, 0x64, 0x48, 0x97, 0xa2, 0x0d, 0xf9, 0x4e, 0x38, 0x19, 0xef, 0x46, 0xa9, 0xde, 0xac, 0xd8,
    0xa8, 0xfa, 0x76, 0x3f, 0xe3, 0x9c, 0x34, 0x3f, 0xf9, 0xdc, 0xbb, 0xc7, 0xc7, 0x0b, 0x4f, 0x1d,
    0x8a, 0x51, 0xe0, 0x4b, 0xcd, 0xb4, 0x59, 0x31, 0xc8, 0x9f, 0x7e, 0xc9, 0xd9, 0x78, 0x73, 0x64,
    0xea, 0xc5, 0xac, 0x83, 0x34, 0xd3, 0xeb, 0xc3, 0xc5, 0x81, 0xa0, 0xff, 0xfa, 0x13, 0x63, 0xeb,
    0x17, 0x0d, 0xdd, 0x51, 0xb7, 0xf0, 0xda, 0x49, 0xd3, 0x16, 0x55, 0x26, 0x29, 0xd4, 0x68, 0x9e,
    0x2b, 0x16, 0xbe, 0x58, 0x7d, 0x47, 0xa1, 0xfc, 0x8f, 0xf8, 0xb8, 0xd1, 0x7a, 0xd0, 0x31, 0xce,
    0x45, 0xcb, 0x3a, 0x8f, 0x95, 0x16, 0x04, 0x28, 0xaf, 0xd7, 0xfb, 0xca, 0xbb, 0x4b, 0x40, 0x7e,
];

#[inline]
fn read_le32(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(buf[off..off + 4].try_into().unwrap())
}

#[inline]
fn read_le64(buf: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(buf[off..off + 8].try_into().unwrap())
}

#[inline]
fn avalanche(mut x: u64) -> u64 {
    x ^= x >> 37;
    x = x.wrapping_mul(PRIME_MX1);
    x ^= x >> 32;
    x
}

#[inline]
fn xxh64_avalanche(mut x: u64) -> u64 {
    x ^= x >> 33;
    x = x.wrapping_mul(PRIME64_2);
    x ^= x >> 29;
    x = x.wrapping_mul(PRIME64_3);
    x ^= x >> 32;
    x
}

#[inline]
fn rrmxmx(mut h: u64, len: u64) -> u64 {
    h ^= h.rotate_left(49) ^ h.rotate_left(24);
    h = h.wrapping_mul(PRIME_MX2);
    h ^= (h >> 35).wrapping_add(len);
    h = h.wrapping_mul(PRIME_MX2);
    h ^ (h >> 28)
}

#[inline]
fn mix16b(input: &[u8], secret: &[u8], seed: u64) -> u64 {
    let in_lo = read_le64(input, 0);
    let in_hi = read_le64(input, 8);
    let sec_lo = read_le64(secret, 0);
    let sec_hi = read_le64(secret, 8);
    let lo = in_lo ^ sec_lo.wrapping_add(seed);
    let hi = in_hi ^ sec_hi.wrapping_sub(seed);
    let prod = (lo as u128).wrapping_mul(hi as u128);
    (prod as u64) ^ ((prod >> 64) as u64)
}

fn len_0to16(input: &[u8], seed: u64) -> u64 {
    let len = input.len();
    if len > 8 {
        let bitflip_lo =
            (read_le64(&DEFAULT_SECRET, 24) ^ read_le64(&DEFAULT_SECRET, 32)).wrapping_add(seed);
        let bitflip_hi =
            (read_le64(&DEFAULT_SECRET, 40) ^ read_le64(&DEFAULT_SECRET, 48)).wrapping_sub(seed);
        let input_lo = read_le64(input, 0);
        let input_hi = read_le64(input, len - 8);
        let lo = input_lo ^ bitflip_lo;
        let hi = input_hi ^ bitflip_hi;
        let prod = (lo as u128).wrapping_mul(hi as u128);
        let acc = (len as u64)
            .wrapping_add(lo.swap_bytes())
            .wrapping_add(hi)
            .wrapping_add(((prod >> 64) as u64) ^ (prod as u64));
        return avalanche(acc);
    }
    if len >= 4 {
        let seed_mod = seed ^ ((seed as u32).swap_bytes() as u64) << 32;
        let bitflip =
            (read_le64(&DEFAULT_SECRET, 8) ^ read_le64(&DEFAULT_SECRET, 16)).wrapping_sub(seed_mod);
        let in1 = read_le32(input, 0) as u64;
        let in2 = read_le32(input, len - 4) as u64;
        let keyed = (in2.wrapping_add(in1 << 32)) ^ bitflip;
        return rrmxmx(keyed, len as u64);
    }
    if len > 0 {
        let c1 = input[0] as u32;
        let c2 = input[len >> 1] as u32;
        let c3 = input[len - 1] as u32;
        let combined = (c1 << 16) | (c2 << 24) | c3 | ((len as u32) << 8);
        let bitflip = (read_le32(&DEFAULT_SECRET, 0) ^ read_le32(&DEFAULT_SECRET, 4)) as u64;
        let keyed = (combined as u64) ^ bitflip.wrapping_add(seed);
        return xxh64_avalanche(keyed);
    }
    let bitflip = read_le64(&DEFAULT_SECRET, 56) ^ read_le64(&DEFAULT_SECRET, 64);
    xxh64_avalanche(seed ^ bitflip)
}

fn len_17to128(input: &[u8], seed: u64) -> u64 {
    let mut acc = (input.len() as u64).wrapping_mul(PRIME64_1);
    if input.len() > 32 {
        if input.len() > 64 {
            if input.len() > 96 {
                acc = acc.wrapping_add(mix16b(&input[48..], &DEFAULT_SECRET[96..], seed));
                acc = acc.wrapping_add(mix16b(
                    &input[input.len() - 64..],
                    &DEFAULT_SECRET[112..],
                    seed,
                ));
            }
            acc = acc.wrapping_add(mix16b(&input[32..], &DEFAULT_SECRET[64..], seed));
            acc = acc.wrapping_add(mix16b(
                &input[input.len() - 48..],
                &DEFAULT_SECRET[80..],
                seed,
            ));
        }
        acc = acc.wrapping_add(mix16b(&input[16..], &DEFAULT_SECRET[32..], seed));
        acc = acc.wrapping_add(mix16b(
            &input[input.len() - 32..],
            &DEFAULT_SECRET[48..],
            seed,
        ));
    }
    acc = acc.wrapping_add(mix16b(input, &DEFAULT_SECRET[0..], seed));
    acc = acc.wrapping_add(mix16b(
        &input[input.len() - 16..],
        &DEFAULT_SECRET[16..],
        seed,
    ));
    avalanche(acc)
}

fn len_129to240(input: &[u8], seed: u64) -> u64 {
    let mut acc = (input.len() as u64).wrapping_mul(PRIME64_1);
    let nb_rounds = input.len() / 16;
    for i in 0..8 {
        acc = acc.wrapping_add(mix16b(&input[i * 16..], &DEFAULT_SECRET[i * 16..], seed));
    }
    acc = avalanche(acc);
    for i in 8..nb_rounds {
        acc = acc.wrapping_add(mix16b(
            &input[i * 16..],
            &DEFAULT_SECRET[(i - 8) * 16 + 3..],
            seed,
        ));
    }
    acc = acc.wrapping_add(mix16b(
        &input[input.len() - 16..],
        &DEFAULT_SECRET[136 - 17..],
        seed,
    ));
    avalanche(acc)
}

#[inline]
fn accumulate_512(acc: &mut [u64; 8], stripe: &[u8], secret: &[u8]) {
    for i in 0..8 {
        let data_val = read_le64(stripe, i * 8);
        let data_key = data_val ^ read_le64(secret, i * 8);
        acc[i ^ 1] = acc[i ^ 1].wrapping_add(data_val);
        acc[i] = acc[i].wrapping_add(((data_key as u32) as u64).wrapping_mul(data_key >> 32));
    }
}

fn scramble_acc(acc: &mut [u64; 8], secret: &[u8]) {
    for (i, slot) in acc.iter_mut().enumerate() {
        let key = read_le64(secret, i * 8);
        let mut a = *slot;
        a ^= a >> 47;
        a ^= key;
        a = a.wrapping_mul(PRIME32_1 as u64);
        *slot = a;
    }
}

fn hash_long_64b(input: &[u8]) -> u64 {
    let mut acc: [u64; 8] = [
        PRIME32_3 as u64,
        PRIME64_1,
        PRIME64_2,
        PRIME64_3,
        PRIME64_4,
        PRIME32_2 as u64,
        PRIME64_5,
        PRIME32_1 as u64,
    ];
    let stripes_per_block = (DEFAULT_SECRET.len() - 64) / 8;
    let block_len = 64 * stripes_per_block;
    let nb_blocks = (input.len() - 1) / block_len;

    for n in 0..nb_blocks {
        for s in 0..stripes_per_block {
            let stripe = &input[n * block_len + s * 64..];
            accumulate_512(&mut acc, stripe, &DEFAULT_SECRET[s * 8..]);
        }
        scramble_acc(&mut acc, &DEFAULT_SECRET[DEFAULT_SECRET.len() - 64..]);
    }

    let nb_stripes = ((input.len() - 1) - (block_len * nb_blocks)) / 64;
    for s in 0..nb_stripes {
        let stripe = &input[nb_blocks * block_len + s * 64..];
        accumulate_512(&mut acc, stripe, &DEFAULT_SECRET[s * 8..]);
    }
    let last_stripe = &input[input.len() - 64..];
    accumulate_512(
        &mut acc,
        last_stripe,
        &DEFAULT_SECRET[DEFAULT_SECRET.len() - 64 - 7..],
    );

    let mut result = (input.len() as u64).wrapping_mul(PRIME64_1);
    for i in 0..4 {
        let sec = &DEFAULT_SECRET[11 + i * 16..];
        let lo = acc[i * 2] ^ read_le64(sec, 0);
        let hi = acc[i * 2 + 1] ^ read_le64(sec, 8);
        let prod = (lo as u128).wrapping_mul(hi as u128);
        result = result.wrapping_add((prod as u64) ^ ((prod >> 64) as u64));
    }
    avalanche(result)
}

/// Computes the 64-bit XXH3 hash (seed 0) of `input`.
pub fn xxh3_64(input: &[u8]) -> u64 {
    if input.len() <= 16 {
        len_0to16(input, 0)
    } else if input.len() <= 128 {
        len_17to128(input, 0)
    } else if input.len() <= 240 {
        len_129to240(input, 0)
    } else {
        hash_long_64b(input)
    }
}

#[cfg(test)]
mod tests {
    use super::xxh3_64;

    #[test]
    fn xxh3_64_published_vectors() {
        // Empty input
        assert_eq!(xxh3_64(b""), 0x2d06_8005_38d3_94c2);
        // 1..=3 bytes
        assert_eq!(xxh3_64(b"a"), 0xe6c6_32b6_1e96_4e1f);
        assert_eq!(xxh3_64(b"abc"), 0x78af_5f94_892f_3950);
        // 4..=8 bytes
        assert_eq!(xxh3_64(b"abcd"), 0x6497_a96f_53a8_9890);
        // 9..=16 bytes
        assert_eq!(xxh3_64(b"123456789"), 0x72dc_b18b_67a1_7dff);
        assert_eq!(xxh3_64(b"1234567890"), 0x8004_8550_fad2_b420);
        assert_eq!(xxh3_64(&[b'x'; 16]), 0xdf76_ff0d_7f0d_9edf);
        // 17..=128 bytes
        assert_eq!(xxh3_64(&[b'x'; 64]), 0x269c_b9f6_acf8_1244);
        // 129..=240 bytes
        assert_eq!(xxh3_64(&[b'm'; 180]), 0x9fb3_4672_b38c_3abe);
        // >240 bytes
        assert_eq!(xxh3_64(&[b'z'; 512]), 0x8421_bafb_2300_a34b);
        assert_eq!(xxh3_64(&[b'z'; 2000]), 0xc38c_8a2e_28e4_2925);
    }
}
