//! Pure-Rust encoding and digest helpers (`encode.*`).
//!
//! Zero external dependencies so `encode.*` works identically on native hosts
//! and WebAssembly targets (`wasm32-wasip1`, `wasm32-unknown-unknown`).

use serde_json::{Value as JsonValue, json};

/// Base64-encodes UTF-8 text or `Bytes` (standard alphabet by default; supports
/// `url_safe: true` and `no_pad: true`).
pub fn base64(args: &JsonValue) -> JsonValue {
    let input = arg_bytes(args, &["bytes", "text", "value"]);
    let url_safe = args
        .get("url_safe")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let no_pad = args
        .get("no_pad")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    json!({ "text": base64_encode_bytes(&input, url_safe, no_pad) })
}

/// Decodes standard or URL-safe Base64 (padded or unpadded) into UTF-8 text
/// and a byte array.
pub fn base64_decode(args: &JsonValue) -> JsonValue {
    let text = arg_text(args, &["text", "value"]);
    match base64_decode_bytes(&text) {
        Ok(bytes) => match String::from_utf8(bytes.clone()) {
            Ok(decoded) => json!({ "text": decoded, "bytes": bytes }),
            Err(_) => json!({ "text": JsonValue::Null, "bytes": bytes }),
        },
        Err(err) => json!({ "error": err }),
    }
}

/// Hex-encodes UTF-8 text or `Bytes` as lowercase hexadecimal.
pub fn hex(args: &JsonValue) -> JsonValue {
    let input = arg_bytes(args, &["bytes", "text", "value"]);
    json!({ "text": hex_encode_bytes(&input) })
}

/// Decodes a hexadecimal string into UTF-8 text and a byte array.
pub fn hex_decode(args: &JsonValue) -> JsonValue {
    let text = arg_text(args, &["text", "value"]);
    match hex_decode_bytes(&text) {
        Ok(bytes) => match String::from_utf8(bytes.clone()) {
            Ok(decoded) => json!({ "text": decoded, "bytes": bytes }),
            Err(_) => json!({ "text": JsonValue::Null, "bytes": bytes }),
        },
        Err(err) => json!({ "error": err }),
    }
}

/// Computes the SHA-256 digest of UTF-8 text or `Bytes` (`{ hex, base64 }`).
pub fn sha256(args: &JsonValue) -> JsonValue {
    let input = arg_bytes(args, &["bytes", "text", "value"]);
    let digest = sha256_bytes(&input);
    json!({
        "hex": hex_encode_bytes(&digest),
        "base64": base64_encode_bytes(&digest, false, false),
    })
}

/// Computes HMAC-SHA256 (`{ hex, base64 }`) for webhook signatures and request auth.
pub fn hmac_sha256(args: &JsonValue) -> JsonValue {
    let Some(key) = args.get("key").and_then(|v| v.as_str()) else {
        return json!({ "error": "encode.hmac_sha256 requires a 'key' string" });
    };
    let input = arg_bytes(args, &["bytes", "text", "value"]);
    let mac = hmac_sha256_bytes(key.as_bytes(), &input);
    json!({
        "hex": hex_encode_bytes(&mac),
        "base64": base64_encode_bytes(&mac, false, false),
    })
}

pub(crate) fn base64_encode_bytes(input: &[u8], url_safe: bool, no_pad: bool) -> String {
    const STD: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    const URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let table = if url_safe { URL } else { STD };

    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let mut i = 0;
    while i + 3 <= input.len() {
        let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8) | (input[i + 2] as u32);
        out.push(table[((n >> 18) & 0x3f) as usize] as char);
        out.push(table[((n >> 12) & 0x3f) as usize] as char);
        out.push(table[((n >> 6) & 0x3f) as usize] as char);
        out.push(table[(n & 0x3f) as usize] as char);
        i += 3;
    }

    let rem = input.len() - i;
    if rem == 1 {
        let n = (input[i] as u32) << 16;
        out.push(table[((n >> 18) & 0x3f) as usize] as char);
        out.push(table[((n >> 12) & 0x3f) as usize] as char);
        if !no_pad {
            out.push('=');
            out.push('=');
        }
    } else if rem == 2 {
        let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8);
        out.push(table[((n >> 18) & 0x3f) as usize] as char);
        out.push(table[((n >> 12) & 0x3f) as usize] as char);
        out.push(table[((n >> 6) & 0x3f) as usize] as char);
        if !no_pad {
            out.push('=');
        }
    }

    out
}

fn base64_decode_bytes(input: &str) -> Result<Vec<u8>, String> {
    let cleaned: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if cleaned.is_empty() {
        return Ok(Vec::new());
    }

    let stripped = cleaned
        .strip_suffix(b"==")
        .or_else(|| cleaned.strip_suffix(b"="))
        .unwrap_or(&cleaned);

    if stripped.len() % 4 == 1 {
        return Err("invalid base64 length".to_string());
    }

    let mut out = Vec::with_capacity((stripped.len() * 3) / 4);
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    for &b in stripped {
        let val = match b {
            b'A'..=b'Z' => (b - b'A') as u32,
            b'a'..=b'z' => (b - b'a' + 26) as u32,
            b'0'..=b'9' => (b - b'0' + 52) as u32,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            other => {
                return Err(format!("invalid base64 character '{}'", other as char));
            }
        };
        buf = (buf << 6) | val;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }

    Ok(out)
}

fn hex_encode_bytes(input: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(input.len() * 2);
    for &b in input {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn hex_decode_bytes(input: &str) -> Result<Vec<u8>, String> {
    let trimmed = input.trim().strip_prefix("0x").unwrap_or(input.trim());
    if !trimmed.len().is_multiple_of(2) {
        return Err("hex string must have an even number of digits".to_string());
    }
    let bytes = trimmed.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.as_chunks::<2>().0 {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> Result<u8, String> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        other => Err(format!("invalid hex digit '{}'", other as char)),
    }
}

/// FIPS 180-4 SHA-256.
pub(crate) fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64) * 8;
    let mut msg = Vec::with_capacity(data.len() + 72);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0x00);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut digest = [0u8; 32];
    for (idx, word) in h.iter().enumerate() {
        digest[idx * 4..idx * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    digest
}

/// RFC 2104 HMAC-SHA256.
fn hmac_sha256_bytes(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut k_block = [0u8; 64];
    if key.len() > 64 {
        let hashed = sha256_bytes(key);
        k_block[..32].copy_from_slice(&hashed);
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }

    let mut inner = Vec::with_capacity(64 + data.len());
    for b in k_block {
        inner.push(b ^ 0x36);
    }
    inner.extend_from_slice(data);
    let inner_hash = sha256_bytes(&inner);

    let mut outer = Vec::with_capacity(64 + 32);
    for b in k_block {
        outer.push(b ^ 0x5c);
    }
    outer.extend_from_slice(&inner_hash);
    sha256_bytes(&outer)
}

fn arg_text(args: &JsonValue, keys: &[&str]) -> String {
    for key in keys {
        if let Some(s) = args.get(*key).and_then(|v| v.as_str()) {
            return s.to_string();
        }
    }
    if let Some(piped) = args.get("__input") {
        if let Some(s) = piped.as_str() {
            return s.to_string();
        }
        if let Some(obj) = piped.as_object() {
            for key in ["text", "value", "body"] {
                if let Some(s) = obj.get(key).and_then(|v| v.as_str()) {
                    return s.to_string();
                }
            }
        }
    }
    String::new()
}

fn json_to_bytes_envelope(val: &JsonValue) -> Option<Vec<u8>> {
    let obj = val.as_object()?;
    if obj.len() != 1 {
        return None;
    }
    let b64 = obj.get("$bytes")?.as_str()?;
    base64_decode_bytes(b64).ok()
}

fn arg_bytes(args: &JsonValue, keys: &[&str]) -> Vec<u8> {
    for key in keys {
        if let Some(val) = args.get(*key) {
            if let Some(raw) = json_to_bytes_envelope(val) {
                return raw;
            }
            if let Some(s) = val.as_str() {
                return s.as_bytes().to_vec();
            }
        }
    }
    if let Some(piped) = args.get("__input") {
        if let Some(raw) = json_to_bytes_envelope(piped) {
            return raw;
        }
        if let Some(s) = piped.as_str() {
            return s.as_bytes().to_vec();
        }
        if let Some(obj) = piped.as_object() {
            for key in ["bytes", "text", "value", "body"] {
                if let Some(val) = obj.get(key) {
                    if let Some(raw) = json_to_bytes_envelope(val) {
                        return raw;
                    }
                    if let Some(s) = val.as_str() {
                        return s.as_bytes().to_vec();
                    }
                }
            }
        }
    }
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_standard_and_url_safe_round_trip() {
        let enc = base64(&json!({ "text": "user:p@ss+word/1" }));
        assert_eq!(enc["text"], json!("dXNlcjpwQHNzK3dvcmQvMQ=="));
        let dec = base64_decode(&json!({ "text": enc["text"] }));
        assert_eq!(dec["text"], json!("user:p@ss+word/1"));

        let url_enc = base64(&json!({
            "text": "subjects?_d=1",
            "url_safe": true,
            "no_pad": true
        }));
        assert_eq!(url_enc["text"], json!("c3ViamVjdHM_X2Q9MQ"));
        let url_dec = base64_decode(&json!({ "text": url_enc["text"] }));
        assert_eq!(url_dec["text"], json!("subjects?_d=1"));
    }

    #[test]
    fn hex_round_trip() {
        let enc = hex(&json!({ "text": "grapheme" }));
        assert_eq!(enc["text"], json!("6772617068656d65"));
        let dec = hex_decode(&json!({ "text": enc["text"] }));
        assert_eq!(dec["text"], json!("grapheme"));
    }

    #[test]
    fn sha256_matches_nist_vectors() {
        let empty = sha256(&json!({ "text": "" }));
        assert_eq!(
            empty["hex"],
            json!("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855")
        );

        let abc = sha256(&json!({ "text": "abc" }));
        assert_eq!(
            abc["hex"],
            json!("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        );
    }

    #[test]
    fn hmac_sha256_matches_rfc4231_test_case_2() {
        // RFC 4231 Test Case 2: key = "Jefe", data = "what do ya want for nothing?"
        let out = hmac_sha256(&json!({
            "key": "Jefe",
            "text": "what do ya want for nothing?"
        }));
        assert_eq!(
            out["hex"],
            json!("5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843")
        );
    }
}
