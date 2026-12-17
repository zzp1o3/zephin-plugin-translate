//! Edge 朗读服务的 Sec-MS-GEC **v2** 令牌。
//!
//! 逐常量移植自上游 `rany2/edge-tts` 的 `drm.py`（与旧 PowerToys fork 的
//! `EdgeTtsDrm.cs` 一致）：v2 散列使用自定义初始状态/调度表/σ 调整常量，
//! 外加 CS64 校验和，最终令牌形如 `<16 hex>-<64 hex>`。不要改动任何常量位。

use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

pub const TRUSTED_CLIENT_TOKEN: &str = "6A5AA1D4EAFF4E9FB37E23D68491D6F4";
pub const CHROMIUM_FULL_VERSION: &str = "143.0.3650.75";

const WIN_EPOCH: f64 = 11644473600.0;

const SHA256_INITIAL: [u32; 8] = [
    0x6A09E667, 0xBB67AE85, 0x3C6EF372, 0xA54FF53A, 0x510E527F, 0x9B05688C, 0x1F83D9AB, 0x5BE0CD19,
];

const SHA256_STATE: [u32; 8] = [
    0xFD9FBEA2, 0x91243CE7, 0xBE499094, 0xCD2E1E0A, 0x6C006F49, 0x04BD35AB, 0xFEB0A7E4, 0x03EFFBD2,
];

const SHA256_SCHEDULE: [u32; 14] = [
    0xEB24BF9E, 0x1558691F, 0xA0C09EE2, 0x0CFA32BA, 0xA622EE8C, 0xD1DD9491, 0xC0DD25A0,
    0xF9E70AB6, 0xF0C31573, 0x7058CE4E, 0x7188E606, 0x00E5AB33, 0xD258B060, 0x72766564,
];

const SHA256_ROUND_CONSTANTS: [u32; 64] = [
    0x428A2F98, 0x71374491, 0xB5C0FBCF, 0xE9B5DBA5, 0x3956C25B, 0x59F111F1, 0x923F82A4, 0xAB1C5ED5,
    0xD807AA98, 0x12835B01, 0x243185BE, 0x550C7DC3, 0x72BE5D74, 0x80DEB1FE, 0x9BDC06A7, 0xC19BF174,
    0xE49B69C1, 0xEFBE4786, 0x0FC19DC6, 0x240CA1CC, 0x2DE92C6F, 0x4A7484AA, 0x5CB0A9DC, 0x76F988DA,
    0x983E5152, 0xA831C66D, 0xB00327C8, 0xBF597FC7, 0xC6E00BF3, 0xD5A79147, 0x06CA6351, 0x14292967,
    0x27B70A85, 0x2E1B2138, 0x4D2C6DFC, 0x53380D13, 0x650A7354, 0x766A0ABB, 0x81C2C92E, 0x92722C85,
    0xA2BFE8A1, 0xA81A664B, 0xC24B8B70, 0xC76C51A3, 0xD192E819, 0xD6990624, 0xF40E3585, 0x106AA070,
    0x19A4C116, 0x1E376C08, 0x2748774C, 0x34B0BCB5, 0x391C0CB3, 0x4ED8AA4A, 0x5B9CCA4F, 0x682E6FF3,
    0x748F82EE, 0x78A5636F, 0x84C87814, 0x8CC70208, 0x90BEFFFA, 0xA4506CEB, 0xBEF9A3F7, 0xC67178F2,
];

const SHA256_ADJUSTMENT: u32 = 0xC9DC06A7;

const SHA256_BLOCK_CONSTANTS: [u32; 64] = [
    0x428A2F98, 0x71374491, 0xB5C0FBCF, 0xE9B5DBA5, 0x3956C25B, 0x59F111F1, 0x923F82A4, 0xAB1C5ED5,
    0xD807AA98, 0x12835B01, 0x243185BE, 0x550C7DC3, 0x72BE5D74, 0x80DEB1FE, 0xC9DC06A7, 0xC19BF174,
    0xE49B69C1, 0xEFBE4786, 0x0FC19DC6, 0x240CA1CC, 0x2DE92C6F, 0x4A7484AA, 0x5CB0A9DC, 0x76F988DA,
    0x983E5152, 0xA831C66D, 0xB00327C8, 0xBF597FC7, 0xC6E00BF3, 0xD5A79147, 0x06CA6351, 0x14292967,
    0x27B70A85, 0x2E1B2138, 0x4D2C6DFC, 0x53380D13, 0x650A7354, 0x766A0ABB, 0x81C2C92E, 0x92722C85,
    0xA2BFE8A1, 0xA81A664B, 0xC24B8B70, 0xC76C51A3, 0xD192E819, 0xD6990624, 0xF40E3585, 0x106AA070,
    0x19A4C116, 0x1E376C08, 0x2748774C, 0x34B0BCB5, 0x391C0CB3, 0x4ED8AA4A, 0x5B9CCA4F, 0x682E6FF3,
    0x748F82EE, 0x78A5636F, 0x84C87814, 0x8CC70208, 0x90BEFFFA, 0xA4506CEB, 0xBEF9A3F7, 0xC67178F2,
];

const SHA256_SIGMA0_ADJUSTMENT: u32 = 0x059C0B80;
const SHA256_SIGMA1_ADJUSTMENT: u32 = 0x000B92C0;

const CS64_COEFFICIENTS: [(u32, u32); 14] = [
    (0xE82E91B1, 0xB32700D0),
    (0x44DE24C6, 0x88DFF51D),
    (0x3BEB65BC, 0x29514038),
    (0xC89C5933, 0xB328CBDF),
    (0x8D1EC211, 0xD405B4D5),
    (0x314EF5D5, 0x26E55F3C),
    (0xE92491B1, 0x607801C6),
    (0xF0A5B9D5, 0x82B2C1FB),
    (0x06064CF3, 0xFA51A3DA),
    (0xDA79FA60, 0x207CC464),
    (0xBED20560, 0x3C3C74F3),
    (0x89F9C9F8, 0xD2D14B61),
    (0x35FA38C6, 0xBB04A2C1),
    (0xCB49E3C6, 0xC5626167),
];

const CS64_FACTOR: u32 = 0x82893933;
const CS64_ADJUSTMENT0: u32 = 0xF2F90B1A;
const CS64_ADJUSTMENT1: u32 = 0x0B1A0000;

/// 本机时钟偏差（秒）：连接被 403 拒时按服务器 Date 校正一次并重试。
static CLOCK_SKEW_SECONDS: Mutex<f64> = Mutex::new(0.0);

fn now_unix_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn adjust_clock_skew_from_server() {
    if let Some(server_secs) = crate::http::head_date_unix("https://speech.platform.bing.com/") {
        let skew = server_secs as f64 - now_unix_seconds();
        if let Ok(mut guard) = CLOCK_SKEW_SECONDS.lock() {
            *guard += skew;
        }
    }
}

fn rotl16(value: u32) -> u32 {
    value.rotate_left(16)
}

fn sigma0(value: u32) -> u32 {
    (value >> 7) ^ (value << 25) ^ (value >> 18) ^ (value << 14) ^ (value >> 3)
}

fn sigma1(value: u32) -> u32 {
    (value >> 17) ^ (value << 15) ^ (value >> 19) ^ (value << 13) ^ (value >> 10)
}

fn rounds(
    state: &[u32; 8],
    words: &[u32; 64],
    constants: &[u32; 64],
    first_round: usize,
) -> [u32; 8] {
    let mut a = state[0];
    let mut b = state[1];
    let mut c = state[2];
    let mut d = state[3];
    let mut e = state[4];
    let mut f = state[5];
    let mut g = state[6];
    let mut h = state[7];
    for i in first_round..64 {
        let t1 = h
            .wrapping_add(
                e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25),
            )
            .wrapping_add(g ^ (e & (f ^ g)))
            .wrapping_add(constants[i])
            .wrapping_add(words[i]);
        let t2 = (a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22))
            .wrapping_add((a & b) | (c & (a | b)));
        let old_a = a;
        let old_b = b;
        let old_c = c;
        let old_d = d;
        let old_e = e;
        let old_f = f;
        let old_g = g;
        a = t1.wrapping_add(t2);
        b = old_a;
        c = old_b;
        d = old_c;
        e = old_d.wrapping_add(t1);
        f = old_e;
        g = old_f;
        h = old_g;
    }
    [a, b, c, d, e, f, g, h]
}

fn expand_schedule(words: &mut [u32; 64], first_word: usize) {
    for index in first_word..64 {
        let x = words[index - 2];
        let y = words[index - 15];
        words[index] = sigma1(x)
            .wrapping_add(words[index - 7])
            .wrapping_add(sigma0(y))
            .wrapping_add(words[index - 16]);
    }
}

fn sha256_init(salt: &[u8]) -> [u32; 8] {
    let mut words = [0u32; 64];
    words[14] = ((salt[0] as u32) << 16) | ((salt[1] as u32) << 8) | (salt[2] as u32);
    words[15] = ((salt[3] as u32) << 24)
        | ((salt[4] as u32) << 16)
        | ((salt[5] as u32) << 8)
        | (salt[6] as u32);

    for index in 16..30 {
        let mut value = SHA256_SCHEDULE[index - 16];
        if index - 2 >= 14 {
            let s = if index == 16 {
                sigma1(words[index - 2]) ^ SHA256_SIGMA1_ADJUSTMENT
            } else {
                sigma1(words[index - 2])
            };
            value = value.wrapping_add(s);
        }
        if index - 7 >= 14 {
            value = value.wrapping_add(words[index - 7]);
        }
        if index - 15 >= 14 {
            let s = if index == 29 {
                sigma0(words[index - 15]) ^ SHA256_SIGMA0_ADJUSTMENT
            } else {
                sigma0(words[index - 15])
            };
            value = value.wrapping_add(s);
        }
        words[index] = value;
    }
    words[30] = sigma1(words[28])
        .wrapping_add(words[23])
        .wrapping_add(sigma0(words[15]))
        .wrapping_add(words[14])
        .wrapping_add(SHA256_ADJUSTMENT.wrapping_sub(SHA256_ROUND_CONSTANTS[14]));
    expand_schedule(&mut words, 31);
    let working = rounds(&SHA256_STATE, &words, &SHA256_BLOCK_CONSTANTS, 14);
    let mut result = [0u32; 8];
    for i in 0..8 {
        result[i] = SHA256_INITIAL[i].wrapping_add(working[i]);
    }
    result
}

fn sha256_digest(data: &[u8]) -> [u8; 32] {
    let length = 57usize + data.len();
    let remainder = (55i64 - length as i64).rem_euclid(64) as usize;
    let message_bytes = data.len() - 7;
    let padded_len = message_bytes + 1 + remainder + 8;
    let mut padded = vec![0u8; padded_len];
    padded[..message_bytes].copy_from_slice(&data[7..]);
    padded[message_bytes] = 0x80;
    let bit_length = (length as u64).wrapping_mul(8);
    for i in 0..8 {
        padded[padded_len - 1 - i] = (bit_length >> (8 * i)) as u8;
    }

    let mut state = sha256_init(&data[..7]);
    let mut offset = 0usize;
    while offset + 64 <= padded_len {
        let mut words = [0u32; 64];
        for i in 0..16 {
            let o = offset + i * 4;
            words[i] = ((padded[o] as u32) << 24)
                | ((padded[o + 1] as u32) << 16)
                | ((padded[o + 2] as u32) << 8)
                | (padded[o + 3] as u32);
        }
        expand_schedule(&mut words, 16);
        let working = rounds(&state, &words, &SHA256_ROUND_CONSTANTS, 0);
        for i in 0..8 {
            state[i] = state[i].wrapping_add(working[i]);
        }
        offset += 64;
    }

    let mut digest = [0u8; 32];
    for i in 0..8 {
        digest[i * 4] = (state[i] >> 24) as u8;
        digest[i * 4 + 1] = (state[i] >> 16) as u8;
        digest[i * 4 + 2] = (state[i] >> 8) as u8;
        digest[i * 4 + 3] = state[i] as u8;
    }
    digest
}

fn words_le4_even(data: &[u8]) -> Vec<u32> {
    let padded = data.len().div_ceil(4) * 4;
    let mut word_count = padded / 4;
    if word_count % 2 != 0 {
        word_count += 1;
    }
    let mut words = vec![0u32; word_count];
    for (i, word) in words.iter_mut().enumerate() {
        let offset = i * 4;
        let mut w = 0u32;
        for b in (0..4).rev() {
            let byte = if offset + b < data.len() {
                data[offset + b] as u32
            } else {
                0
            };
            w = (w << 8) | byte;
        }
        *word = w;
    }
    words
}

fn cs64_digest(data: &[u8], digest: &[u8; 32]) -> (u32, u32) {
    let key_a = u32::from_le_bytes([digest[0], digest[1], digest[2], digest[3]]) | 1;
    let key_b = u32::from_le_bytes([digest[4], digest[5], digest[6], digest[7]]) | 1;
    let factor_a = key_a.wrapping_mul(CS64_FACTOR);
    let factor_b = key_b.wrapping_mul(CS64_FACTOR);

    let mut terms: Vec<u32> = Vec::with_capacity(32);
    let mut offsets: Vec<u32> = Vec::with_capacity(32);
    for (i, (coeff, offset)) in CS64_COEFFICIENTS.iter().enumerate() {
        let factor = if i % 2 == 0 { factor_a } else { factor_b };
        terms.push(coeff.wrapping_mul(factor));
        offsets.push(*offset);
    }

    let mut with_prefix = Vec::with_capacity(data.len() + 1);
    with_prefix.push(0u8);
    with_prefix.extend_from_slice(data);
    let words = words_le4_even(&with_prefix);
    for word in words {
        let mut term = word.wrapping_mul(if terms.len() % 2 == 0 { key_a } else { key_b });
        let mut offset = rotl16(word).wrapping_mul(if terms.len() % 2 == 0 {
            0xEF0569FB
        } else {
            0xC31713DB
        });
        if terms.len() == 14 {
            term = term.wrapping_add(CS64_ADJUSTMENT0.wrapping_mul(factor_a));
            offset = offset.wrapping_add(CS64_ADJUSTMENT1);
        }
        terms.push(term);
        offsets.push(offset);
    }

    let mut swap_acc: u32 = 0;
    let mut swap_last: u32 = 0;
    let mut state: u32 = 0;
    let mut acc: u32 = 0;
    let mut i = 0usize;
    while i + 1 < terms.len() {
        let x = terms[i];
        let y = terms[i + 1];
        let mut t = rotl16(offsets[i].wrapping_add(x));
        let mut q = t.wrapping_mul(0x76F50F34);
        swap_acc = swap_acc
            .wrapping_add(rotl16(q).wrapping_mul(0xC3EFEA97))
            .wrapping_add(q);
        t = rotl16(offsets[i + 1].wrapping_add(y));
        q = t.wrapping_mul(0x1881CE3C);
        swap_last = rotl16(q).wrapping_mul(0x35BD1EC9).wrapping_add(q);
        swap_acc = swap_acc.wrapping_add(swap_last);

        state = state.wrapping_mul(key_a).wrapping_add(x);
        state = rotl16(state).wrapping_mul(0xCF98B111);
        state = rotl16(state).wrapping_mul(0x87085B9F);
        state = rotl16(state).wrapping_mul(0x12CEB96D);
        state = rotl16(state).wrapping_mul(0x257E1D83);
        acc = acc.wrapping_add(state);
        t = state.wrapping_mul(key_b).wrapping_add(y);
        t = rotl16(t).wrapping_mul(0xA27416F5);
        t = rotl16(t).wrapping_mul(0xD38396FF);
        state = rotl16(rotl16(t).wrapping_mul(0x7C932B89)).wrapping_mul(0xBFA49F69);
        acc = acc.wrapping_add(state);
        i += 2;
    }

    (swap_last ^ state, swap_acc ^ acc)
}

/// 生成当前时间的 Sec-MS-GEC v2 令牌（`<16 hex>-<64 hex>`）。
pub fn generate_sec_ms_gec() -> String {
    let skew = CLOCK_SKEW_SECONDS
        .lock()
        .map(|g| *g)
        .unwrap_or(0.0);
    generate_sec_ms_gec_at(now_unix_seconds() + skew)
}

fn generate_sec_ms_gec_at(now_secs: f64) -> String {
    let mut ticks = now_secs;
    ticks += WIN_EPOCH;
    ticks -= ticks % 300.0;
    ticks *= 1e9 / 100.0;
    let to_hash = format!("{ticks:.0}{TRUSTED_CLIENT_TOKEN}");
    let data = to_hash.as_bytes();
    let digest = sha256_digest(data);
    let (swap_last, swap_acc) = cs64_digest(data, &digest);
    let mut cs64_bytes = [0u8; 8];
    cs64_bytes[..4].copy_from_slice(&swap_last.to_le_bytes());
    cs64_bytes[4..].copy_from_slice(&swap_acc.to_le_bytes());
    let mut cs64 = String::with_capacity(16);
    for b in cs64_bytes {
        use std::fmt::Write as _;
        let _ = write!(cs64, "{b:02X}");
    }
    let mut hex_digest = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(hex_digest, "{b:02X}");
    }
    format!("{cs64}-{hex_digest}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_shape_and_determinism() {
        let a = generate_sec_ms_gec_at(1_700_000_000.0);
        let b = generate_sec_ms_gec_at(1_700_000_000.0);
        assert_eq!(a, b);
        let (cs64, digest) = a.split_once('-').unwrap();
        assert_eq!(cs64.len(), 16);
        assert_eq!(digest.len(), 64);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit() || c == '-'));
        assert!(a.chars().all(|c| !c.is_ascii_lowercase()));
    }
}
