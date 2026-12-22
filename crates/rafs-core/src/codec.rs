use crate::error::{RafsError, RafsResult};
use crate::types::Hash32;
use rand::RngCore;
use sha2::{Digest, Sha256};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn compute_crc32c(data: &[u8]) -> u32 {
    crc32fast::hash(data)
}

pub fn compute_sha256(data: &[u8]) -> Hash32 {
    let mut hasher = Sha256::new();
    hasher.update(data);
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

pub fn hash_to_hex(hash: &Hash32) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for &b in hash {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn hex_to_hash(hex: &str) -> RafsResult<Hash32> {
    if hex.len() != 64 {
        return Err(RafsError::InvalidArgument(format!(
            "expected 64 hex chars, got {}",
            hex.len()
        )));
    }
    let mut out = [0u8; 32];
    let bytes = hex.as_bytes();
    for i in 0..32 {
        let hi = decode_nibble(bytes[2 * i])?;
        let lo = decode_nibble(bytes[2 * i + 1])?;
        out[i] = (hi << 4) | lo;
    }
    Ok(out)
}

fn decode_nibble(b: u8) -> RafsResult<u8> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(RafsError::InvalidArgument(format!("invalid hex byte: {b}"))),
    }
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn generate_uuid_v4() -> [u8; 16] {
    let mut bytes = [0u8; 16];
    rand::rng().fill_bytes(&mut bytes);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    bytes
}

pub fn normalize_path(raw: &str) -> RafsResult<String> {
    if raw.contains('\0') {
        return Err(RafsError::InvalidArgument("path contains NUL byte".into()));
    }
    let mut stack: Vec<&str> = Vec::new();
    for part in raw.split('/') {
        match part {
            "" | "." => continue,
            ".." => {
                stack.pop();
            }
            seg => stack.push(seg),
        }
    }
    if stack.is_empty() {
        Ok("/".to_string())
    } else {
        Ok(format!("/{}", stack.join("/")))
    }
}

pub fn split_path_components(raw: &str) -> RafsResult<Vec<String>> {
    let norm = normalize_path(raw)?;
    if norm == "/" {
        return Ok(Vec::new());
    }
    Ok(norm[1..].split('/').map(|s| s.to_string()).collect())
}

pub fn validate_ref_name(name: &str) -> RafsResult<()> {
    if name.is_empty() || name.len() > 128 {
        return Err(RafsError::InvalidArgument(
            "ref name must be 1..=128 characters".into(),
        ));
    }
    if name == "." || name == ".." || name.starts_with('/') || name.ends_with('/') {
        return Err(RafsError::InvalidArgument(format!(
            "invalid ref name: '{name}'"
        )));
    }
    let valid = name.bytes().all(|b| {
        b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'@' | b':')
    });
    if !valid {
        return Err(RafsError::InvalidArgument(format!(
            "ref name '{name}' contains unsupported characters"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_and_paths_round_trip() {
        let h = compute_sha256(b"rafs-cow");
        let hex = hash_to_hex(&h);
        assert_eq!(hex_to_hash(&hex).unwrap(), h);
        assert_eq!(normalize_path("a/b/../c//d/").unwrap(), "/a/c/d");
        assert_eq!(normalize_path("/").unwrap(), "/");
        assert_eq!(split_path_components("/x/y").unwrap(), vec!["x", "y"]);
        assert!(validate_ref_name("agent-01_run.2").is_ok());
        assert!(validate_ref_name("../bad").is_err());
    }
}
