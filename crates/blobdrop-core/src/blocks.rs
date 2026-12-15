//! Splitting a file into Azure block-blob blocks.

use base64::{Engine, engine::general_purpose::STANDARD};

pub const MIB: u64 = 1024 * 1024;
/// Azure limits: 50,000 blocks per blob, 4,000 MiB per block.
pub const MAX_BLOCKS: u64 = 50_000;
pub const MAX_BLOCK_SIZE: u64 = 4_000 * MIB;

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error("{0} bytes is larger than Azure's block blob limit")]
pub struct TooLarge(pub u64);

/// The configured size, raised (in whole MiB) when the file would need more than 50,000 blocks.
pub fn block_size_for(file_size: u64, configured: u64) -> Result<u64, TooLarge> {
    let needed = file_size.div_ceil(MAX_BLOCKS).div_ceil(MIB) * MIB;
    let size = configured.max(needed);
    if size > MAX_BLOCK_SIZE {
        Err(TooLarge(file_size))
    } else {
        Ok(size)
    }
}

pub fn block_count(file_size: u64, block_size: u64) -> u64 {
    file_size.div_ceil(block_size)
}

/// Block IDs must be the same length within a blob: base64 of a fixed-width index.
pub fn block_id(index: u64) -> String {
    STANDARD.encode(format!("blk{index:010}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configured_size_is_kept_for_normal_files() {
        assert_eq!(block_size_for(5 * 1024 * MIB, 8 * MIB), Ok(8 * MIB));
        assert_eq!(block_size_for(0, 8 * MIB), Ok(8 * MIB));
    }

    #[test]
    fn size_grows_past_50000_blocks() {
        let file = 8 * MIB * MAX_BLOCKS + 1;
        let size = block_size_for(file, 8 * MIB).unwrap();
        assert_eq!(size, 9 * MIB);
        assert!(block_count(file, size) <= MAX_BLOCKS);
    }

    #[test]
    fn beyond_azure_limit_is_an_error() {
        let file = MAX_BLOCK_SIZE * MAX_BLOCKS + 1;
        assert_eq!(block_size_for(file, 8 * MIB), Err(TooLarge(file)));
    }

    #[test]
    fn counts_round_up() {
        assert_eq!(block_count(0, 8), 0);
        assert_eq!(block_count(8, 8), 1);
        assert_eq!(block_count(9, 8), 2);
    }

    #[test]
    fn ids_are_equal_length_and_distinct() {
        let a = block_id(0);
        let b = block_id(49_999);
        assert_eq!(a.len(), b.len());
        assert_ne!(a, b);
        assert!(a.len() <= 64);
    }
}
