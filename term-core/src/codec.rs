//! Small encoders: base64, OpenSSH ed25519 public key lines.

use heapless::String;

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const ED25519: &[u8] = b"ssh-ed25519";
/// Length of the SSH wire blob of an ed25519 public key.
const ED25519_BLOB_LEN: usize = 4 + 11 + 4 + 32;

/// Base64-encode `data` into `out`. Returns false if `out` is too small.
pub fn base64_encode<const N: usize>(data: &[u8], pad: bool, out: &mut String<N>) -> bool {
    for chunk in data.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        let chars = chunk.len() + 1;
        for i in 0..4 {
            let c = if i < chars {
                B64[((n >> (18 - 6 * i)) & 0x3F) as usize] as char
            } else if pad {
                '='
            } else {
                continue;
            };
            if out.push(c).is_err() {
                return false;
            }
        }
    }
    true
}

/// Decode standard base64 (padding optional). Returns the decoded length.
/// Strict: no characters after the padding, no impossible lengths, no
/// stray bits in the last character.
pub fn base64_decode(s: &str, out: &mut [u8]) -> Option<usize> {
    let bytes = s.as_bytes();
    let data_len = bytes.iter().position(|&c| c == b'=').unwrap_or(bytes.len());
    let pad = &bytes[data_len..];
    if pad.len() > 2 || pad.iter().any(|&c| c != b'=') || data_len % 4 == 1 {
        return None;
    }
    if !pad.is_empty() && !(data_len + pad.len()).is_multiple_of(4) {
        return None;
    }
    let mut acc = 0u32;
    let mut bits = 0u32;
    let mut len = 0;
    for &c in &bytes[..data_len] {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            *out.get_mut(len)? = (acc >> bits) as u8;
            len += 1;
        }
    }
    // Leftover bits of the last character must be zero (canonical form).
    if acc & ((1 << bits) - 1) != 0 {
        return None;
    }
    Some(len)
}

fn ed25519_blob(key: &[u8; 32]) -> [u8; ED25519_BLOB_LEN] {
    let mut b = [0u8; ED25519_BLOB_LEN];
    b[0..4].copy_from_slice(&(ED25519.len() as u32).to_be_bytes());
    b[4..15].copy_from_slice(ED25519);
    b[15..19].copy_from_slice(&32u32.to_be_bytes());
    b[19..].copy_from_slice(key);
    b
}

/// `ssh-ed25519 AAAA... comment` (for authorized_keys on other hosts).
pub fn openssh_pubkey_line(key: &[u8; 32], comment: &str) -> String<160> {
    let mut s = String::new();
    let _ = s.push_str("ssh-ed25519 ");
    base64_encode(&ed25519_blob(key), true, &mut s);
    if !comment.is_empty() {
        let _ = s.push(' ');
        let _ = s.push_str(comment);
    }
    s
}

/// Parse an authorized_keys style line: `ssh-ed25519 <base64> [comment]`.
/// Returns the raw 32-byte key and the comment.
pub fn parse_openssh_pubkey(line: &str) -> Result<([u8; 32], &str), &'static str> {
    // Fields are separated by any run of spaces or tabs (as pasted).
    let line = line.trim();
    let (alg, rest) = line.split_once([' ', '\t']).ok_or("missing key data")?;
    let rest = rest.trim_start();
    let (b64, comment) = rest.split_once([' ', '\t']).unwrap_or((rest, ""));
    let comment = comment.trim();
    if alg != "ssh-ed25519" {
        return Err("only ssh-ed25519 keys are supported");
    }
    let mut blob = [0u8; 64];
    let n = base64_decode(b64, &mut blob).ok_or("invalid base64")?;
    if n != ED25519_BLOB_LEN {
        return Err("bad key length");
    }
    let mut key = [0u8; 32];
    key.copy_from_slice(&blob[19..51]);
    if blob[..19] != ed25519_blob(&key)[..19] {
        return Err("key blob does not match ssh-ed25519");
    }
    Ok((key, comment))
}
