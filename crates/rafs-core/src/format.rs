use crate::codec::{compute_crc32c, generate_uuid_v4};
use crate::error::{RafsError, RafsResult};
use crate::types::Hash32;

pub const MAGIC: [u8; 8] = *b"RAFS0001";
pub const EXTENT_MAGIC: [u8; 4] = *b"REXT";
pub const WAL_MAGIC: [u8; 4] = *b"RWAL";
pub const FORMAT_VERSION: u32 = 1;
pub const BLOCK_SIZE: usize = 4096;

pub const SUPERBLOCK_A_OFFSET: u64 = 0;
pub const SUPERBLOCK_B_OFFSET: u64 = 4096;
pub const WAL_REGION_OFFSET: u64 = 8192;
pub const DEFAULT_WAL_REGION_SIZE: u64 = 4 * 1024 * 1024;
pub const DATA_REGION_OFFSET: u64 = WAL_REGION_OFFSET + DEFAULT_WAL_REGION_SIZE;

pub const EXTENT_HEADER_SIZE: usize = 64;
pub const WAL_HEADER_SIZE: usize = 48;

pub const FEAT_COW_BRANCHES: u64 = 1 << 0;
pub const FEAT_CONTENT_DEDUP: u64 = 1 << 1;
pub const FEAT_GUARDRAILS: u64 = 1 << 2;
pub const FEAT_QUOTAS: u64 = 1 << 3;
pub const FEAT_AUDIT_FEED: u64 = 1 << 4;

pub const ALL_SUPPORTED_FEATURES: u64 =
    FEAT_COW_BRANCHES | FEAT_CONTENT_DEDUP | FEAT_GUARDRAILS | FEAT_QUOTAS | FEAT_AUDIT_FEED;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Superblock {
    pub format_version: u32,
    pub block_size: u32,
    pub volume_uuid: [u8; 16],
    pub generation: u64,
    pub wal_epoch: u64,
    pub commit_seq: u64,
    pub checkpoint_offset: u64,
    pub checkpoint_len: u64,
    pub checkpoint_crc32c: u32,
    pub wal_region_offset: u64,
    pub wal_region_size: u64,
    pub data_region_offset: u64,
    pub next_write_offset: u64,
    pub feature_flags: u64,
    pub degraded_ro: bool,
    pub wal_fenced: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtentHeader {
    pub extent_id: u64,
    pub payload_len: u32,
    pub crc32c: u32,
    pub sha256: Hash32,
    pub flags: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalFrameHeader {
    pub wal_epoch: u64,
    pub tx_id: u64,
    pub commit_seq: u64,
    pub payload_len: u32,
    pub payload_crc32c: u32,
    pub flags: u32,
}

pub fn new_superblock(wal_region_size: u64) -> Superblock {
    let wal_sz = wal_region_size.max(64 * 1024);
    let data_off = WAL_REGION_OFFSET + wal_sz;
    Superblock {
        format_version: FORMAT_VERSION,
        block_size: BLOCK_SIZE as u32,
        volume_uuid: generate_uuid_v4(),
        generation: 1,
        wal_epoch: 1,
        commit_seq: 0,
        checkpoint_offset: 0,
        checkpoint_len: 0,
        checkpoint_crc32c: 0,
        wal_region_offset: WAL_REGION_OFFSET,
        wal_region_size: wal_sz,
        data_region_offset: data_off,
        next_write_offset: data_off,
        feature_flags: ALL_SUPPORTED_FEATURES,
        degraded_ro: false,
        wal_fenced: false,
    }
}

pub fn encode_superblock(sb: &Superblock) -> [u8; BLOCK_SIZE] {
    let mut buf = [0u8; BLOCK_SIZE];
    buf[0..8].copy_from_slice(&MAGIC);
    buf[8..12].copy_from_slice(&sb.format_version.to_le_bytes());
    buf[12..16].copy_from_slice(&sb.block_size.to_le_bytes());
    buf[16..32].copy_from_slice(&sb.volume_uuid);
    buf[32..40].copy_from_slice(&sb.generation.to_le_bytes());
    buf[40..48].copy_from_slice(&sb.wal_epoch.to_le_bytes());
    buf[48..56].copy_from_slice(&sb.commit_seq.to_le_bytes());
    buf[56..64].copy_from_slice(&sb.checkpoint_offset.to_le_bytes());
    buf[64..72].copy_from_slice(&sb.checkpoint_len.to_le_bytes());
    buf[72..76].copy_from_slice(&sb.checkpoint_crc32c.to_le_bytes());
    let status_bits: u32 = (u32::from(sb.degraded_ro)) | (u32::from(sb.wal_fenced) << 1);
    buf[76..80].copy_from_slice(&status_bits.to_le_bytes());
    buf[80..88].copy_from_slice(&sb.wal_region_offset.to_le_bytes());
    buf[88..96].copy_from_slice(&sb.wal_region_size.to_le_bytes());
    buf[96..104].copy_from_slice(&sb.data_region_offset.to_le_bytes());
    buf[104..112].copy_from_slice(&sb.next_write_offset.to_le_bytes());
    buf[112..120].copy_from_slice(&sb.feature_flags.to_le_bytes());
    let crc = compute_crc32c(&buf[0..BLOCK_SIZE - 4]);
    buf[BLOCK_SIZE - 4..BLOCK_SIZE].copy_from_slice(&crc.to_le_bytes());
    buf
}

pub fn decode_superblock(buf: &[u8; BLOCK_SIZE]) -> RafsResult<Superblock> {
    if buf[0..8] != MAGIC {
        return Err(RafsError::Corruption("superblock magic mismatch".into()));
    }
    let stored_crc = u32::from_le_bytes(buf[BLOCK_SIZE - 4..BLOCK_SIZE].try_into().unwrap());
    let actual_crc = compute_crc32c(&buf[0..BLOCK_SIZE - 4]);
    if stored_crc != actual_crc {
        return Err(RafsError::Corruption(format!(
            "superblock crc mismatch: stored={stored_crc:#x} actual={actual_crc:#x}"
        )));
    }
    let format_version = u32::from_le_bytes(buf[8..12].try_into().unwrap());
    if format_version != FORMAT_VERSION {
        return Err(RafsError::IncompatibleFormat(format!(
            "unsupported format_version={format_version}, expected {FORMAT_VERSION}"
        )));
    }
    let block_size = u32::from_le_bytes(buf[12..16].try_into().unwrap());
    if block_size as usize != BLOCK_SIZE {
        return Err(RafsError::IncompatibleFormat(format!(
            "unsupported block_size={block_size}"
        )));
    }
    let feature_flags = u64::from_le_bytes(buf[112..120].try_into().unwrap());
    if (feature_flags & !ALL_SUPPORTED_FEATURES) != 0 {
        return Err(RafsError::IncompatibleFormat(format!(
            "unknown feature_flags={feature_flags:#x}"
        )));
    }
    let status_bits = u32::from_le_bytes(buf[76..80].try_into().unwrap());
    let mut volume_uuid = [0u8; 16];
    volume_uuid.copy_from_slice(&buf[16..32]);
    Ok(Superblock {
        format_version,
        block_size,
        volume_uuid,
        generation: u64::from_le_bytes(buf[32..40].try_into().unwrap()),
        wal_epoch: u64::from_le_bytes(buf[40..48].try_into().unwrap()),
        commit_seq: u64::from_le_bytes(buf[48..56].try_into().unwrap()),
        checkpoint_offset: u64::from_le_bytes(buf[56..64].try_into().unwrap()),
        checkpoint_len: u64::from_le_bytes(buf[64..72].try_into().unwrap()),
        checkpoint_crc32c: u32::from_le_bytes(buf[72..76].try_into().unwrap()),
        wal_region_offset: u64::from_le_bytes(buf[80..88].try_into().unwrap()),
        wal_region_size: u64::from_le_bytes(buf[88..96].try_into().unwrap()),
        data_region_offset: u64::from_le_bytes(buf[96..104].try_into().unwrap()),
        next_write_offset: u64::from_le_bytes(buf[104..112].try_into().unwrap()),
        feature_flags,
        degraded_ro: (status_bits & 1) != 0,
        wal_fenced: (status_bits & 2) != 0,
    })
}

pub fn select_latest_superblock(
    slot_a: &[u8; BLOCK_SIZE],
    slot_b: &[u8; BLOCK_SIZE],
) -> RafsResult<(Superblock, u8)> {
    let a = decode_superblock(slot_a);
    let b = decode_superblock(slot_b);
    match (a, b) {
        (Ok(sa), Ok(sb)) => {
            if sa.volume_uuid != sb.volume_uuid {
                return Err(RafsError::Corruption(
                    "superblock slot A/B volume_uuid mismatch".into(),
                ));
            }
            if sb.generation > sa.generation {
                Ok((sb, 1))
            } else {
                Ok((sa, 0))
            }
        }
        (Ok(sa), Err(_)) => Ok((sa, 0)),
        (Err(_), Ok(sb)) => Ok((sb, 1)),
        (Err(ea), Err(eb)) => Err(RafsError::Corruption(format!(
            "both superblocks invalid: A=({ea}), B=({eb})"
        ))),
    }
}

pub fn encode_extent_header(hdr: &ExtentHeader) -> [u8; EXTENT_HEADER_SIZE] {
    let mut buf = [0u8; EXTENT_HEADER_SIZE];
    buf[0..4].copy_from_slice(&EXTENT_MAGIC);
    buf[4..12].copy_from_slice(&hdr.extent_id.to_le_bytes());
    buf[12..16].copy_from_slice(&hdr.payload_len.to_le_bytes());
    buf[16..20].copy_from_slice(&hdr.crc32c.to_le_bytes());
    buf[20..24].copy_from_slice(&hdr.flags.to_le_bytes());
    buf[24..56].copy_from_slice(&hdr.sha256);
    let hcrc = compute_crc32c(&buf[0..60]);
    buf[60..64].copy_from_slice(&hcrc.to_le_bytes());
    buf
}

pub fn decode_extent_header(buf: &[u8; EXTENT_HEADER_SIZE]) -> RafsResult<ExtentHeader> {
    if buf[0..4] != EXTENT_MAGIC {
        return Err(RafsError::Corruption("extent header magic mismatch".into()));
    }
    let stored = u32::from_le_bytes(buf[60..64].try_into().unwrap());
    let actual = compute_crc32c(&buf[0..60]);
    if stored != actual {
        return Err(RafsError::Corruption("extent header crc mismatch".into()));
    }
    let mut sha256 = [0u8; 32];
    sha256.copy_from_slice(&buf[24..56]);
    Ok(ExtentHeader {
        extent_id: u64::from_le_bytes(buf[4..12].try_into().unwrap()),
        payload_len: u32::from_le_bytes(buf[12..16].try_into().unwrap()),
        crc32c: u32::from_le_bytes(buf[16..20].try_into().unwrap()),
        flags: u32::from_le_bytes(buf[20..24].try_into().unwrap()),
        sha256,
    })
}

pub fn encode_wal_header(hdr: &WalFrameHeader) -> [u8; WAL_HEADER_SIZE] {
    let mut buf = [0u8; WAL_HEADER_SIZE];
    buf[0..4].copy_from_slice(&WAL_MAGIC);
    buf[4..8].copy_from_slice(&hdr.flags.to_le_bytes());
    buf[8..16].copy_from_slice(&hdr.wal_epoch.to_le_bytes());
    buf[16..24].copy_from_slice(&hdr.tx_id.to_le_bytes());
    buf[24..32].copy_from_slice(&hdr.commit_seq.to_le_bytes());
    buf[32..36].copy_from_slice(&hdr.payload_len.to_le_bytes());
    buf[36..40].copy_from_slice(&hdr.payload_crc32c.to_le_bytes());
    let hcrc = compute_crc32c(&buf[0..44]);
    buf[44..48].copy_from_slice(&hcrc.to_le_bytes());
    buf
}

pub fn decode_wal_header(buf: &[u8; WAL_HEADER_SIZE]) -> RafsResult<WalFrameHeader> {
    if buf[0..4] != WAL_MAGIC {
        return Err(RafsError::Corruption("wal header magic mismatch".into()));
    }
    let stored = u32::from_le_bytes(buf[44..48].try_into().unwrap());
    let actual = compute_crc32c(&buf[0..44]);
    if stored != actual {
        return Err(RafsError::Corruption("wal header crc mismatch".into()));
    }
    Ok(WalFrameHeader {
        flags: u32::from_le_bytes(buf[4..8].try_into().unwrap()),
        wal_epoch: u64::from_le_bytes(buf[8..16].try_into().unwrap()),
        tx_id: u64::from_le_bytes(buf[16..24].try_into().unwrap()),
        commit_seq: u64::from_le_bytes(buf[24..32].try_into().unwrap()),
        payload_len: u32::from_le_bytes(buf[32..36].try_into().unwrap()),
        payload_crc32c: u32::from_le_bytes(buf[36..40].try_into().unwrap()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::compute_sha256;

    #[test]
    fn superblock_roundtrip_and_ab_arbitration() {
        let mut sb_a = new_superblock(DEFAULT_WAL_REGION_SIZE);
        let mut sb_b = sb_a.clone();
        sb_b.generation = 5;
        sb_b.commit_seq = 42;
        let enc_a = encode_superblock(&sb_a);
        let enc_b = encode_superblock(&sb_b);
        let (winner, slot) = select_latest_superblock(&enc_a, &enc_b).unwrap();
        assert_eq!(slot, 1);
        assert_eq!(winner.generation, 5);
        assert_eq!(winner.commit_seq, 42);

        let mut corrupted_b = enc_b;
        corrupted_b[40] ^= 0xff;
        let (fallback, fslot) = select_latest_superblock(&enc_a, &corrupted_b).unwrap();
        assert_eq!(fslot, 0);
        assert_eq!(fallback.generation, 1);

        sb_a.feature_flags |= 1 << 60;
        let bad_feat = encode_superblock(&sb_a);
        assert!(matches!(
            decode_superblock(&bad_feat),
            Err(RafsError::IncompatibleFormat(_))
        ));
    }

    #[test]
    fn extent_and_wal_headers_detect_corruption() {
        let eh = ExtentHeader {
            extent_id: 9,
            payload_len: 4096,
            crc32c: 0xdeadbeef,
            sha256: compute_sha256(b"hello"),
            flags: 1,
        };
        let mut ebuf = encode_extent_header(&eh);
        assert_eq!(decode_extent_header(&ebuf).unwrap(), eh);
        ebuf[10] ^= 1;
        assert!(decode_extent_header(&ebuf).is_err());

        let wh = WalFrameHeader {
            wal_epoch: 2,
            tx_id: 77,
            commit_seq: 88,
            payload_len: 128,
            payload_crc32c: 0x12345678,
            flags: 3,
        };
        let mut wbuf = encode_wal_header(&wh);
        assert_eq!(decode_wal_header(&wbuf).unwrap(), wh);
        wbuf[20] ^= 0x80;
        assert!(decode_wal_header(&wbuf).is_err());
    }
}
