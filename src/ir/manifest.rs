//! Front-coded tree manifests (`XMT1`).
//!
//! A tree is a sorted list of `(path, blob oid)`. Shared path prefixes are
//! stored once. The raw bytes are then zstd-compressed for `ir_trees`.

use std::collections::HashMap;
use std::io::{self, Write};

const MAGIC: &[u8; 4] = b"XMT1";

#[derive(Clone, Debug)]
pub struct TreeManifest {
    pub path_to_blob: HashMap<String, Vec<u8>>,
    pub blob_to_paths: HashMap<Vec<u8>, Vec<String>>,
}

pub struct PackedTreeManifest {
    pub zstd_bytes: Vec<u8>,
    pub file_count: u32,
}

pub fn pack_tree_manifest(
    entries: &mut [(String, Vec<u8>)],
    oid_len: u8,
) -> io::Result<PackedTreeManifest> {
    entries.sort_unstable_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
    let mut raw = Vec::with_capacity(entries.len() * 32 + 16);
    raw.write_all(MAGIC)?;
    raw.write_all(&(entries.len() as u32).to_le_bytes())?;
    raw.write_all(&[oid_len])?;
    let mut prev: &[u8] = &[];
    for (path, oid) in entries.iter() {
        if oid.len() < oid_len as usize {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "oid shorter than oid_len",
            ));
        }
        let bytes = path.as_bytes();
        let shared = common_prefix_len(prev, bytes).min(u16::MAX as usize);
        let suffix = &bytes[shared..];
        if suffix.len() > u16::MAX as usize {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "path too long"));
        }
        raw.write_all(&(shared as u16).to_le_bytes())?;
        raw.write_all(&(suffix.len() as u16).to_le_bytes())?;
        raw.write_all(suffix)?;
        raw.write_all(&oid[..oid_len as usize])?;
        prev = bytes;
    }
    let zstd_bytes =
        zstd::bulk::compress(&raw, 3).map_err(|err| io::Error::new(io::ErrorKind::Other, err))?;
    Ok(PackedTreeManifest {
        zstd_bytes,
        file_count: entries.len() as u32,
    })
}

pub fn unpack_tree_manifest(zstd_bytes: &[u8]) -> io::Result<TreeManifest> {
    let raw = zstd::bulk::decompress(zstd_bytes, 32 * 1024 * 1024)
        .map_err(|err| io::Error::new(io::ErrorKind::Other, err))?;
    if raw.len() < 9 || &raw[0..4] != MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid manifest magic",
        ));
    }
    let count = u32::from_le_bytes(raw[4..8].try_into().unwrap()) as usize;
    let oid_len = raw[8] as usize;
    let mut path_to_blob = HashMap::with_capacity(count);
    let mut blob_to_paths: HashMap<Vec<u8>, Vec<String>> = HashMap::with_capacity(count);
    let mut cursor = &raw[9..];
    let mut current = Vec::with_capacity(256);
    for _ in 0..count {
        if cursor.len() < 4 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated entry header",
            ));
        }
        let shared = u16::from_le_bytes(cursor[0..2].try_into().unwrap()) as usize;
        let suffix_len = u16::from_le_bytes(cursor[2..4].try_into().unwrap()) as usize;
        cursor = &cursor[4..];
        if shared > current.len() || cursor.len() < suffix_len + oid_len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "corrupt entry bounds",
            ));
        }
        current.truncate(shared);
        current.extend_from_slice(&cursor[..suffix_len]);
        cursor = &cursor[suffix_len..];
        let oid = cursor[..oid_len].to_vec();
        cursor = &cursor[oid_len..];
        let path = String::from_utf8_lossy(&current).into_owned();
        blob_to_paths
            .entry(oid.clone())
            .or_default()
            .push(path.clone());
        path_to_blob.insert(path, oid);
    }
    Ok(TreeManifest {
        path_to_blob,
        blob_to_paths,
    })
}

fn common_prefix_len(a: &[u8], b: &[u8]) -> usize {
    a.iter().zip(b.iter()).take_while(|(x, y)| x == y).count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_manifest_round_trips_shared_prefixes() {
        let mut entries = vec![
            ("src/ir/mod.rs".into(), vec![1u8; 20]),
            ("src/ir/git.rs".into(), vec![2u8; 20]),
            ("src/main.rs".into(), vec![3u8; 20]),
            ("README.md".into(), vec![1u8; 20]),
        ];
        let packed = pack_tree_manifest(&mut entries, 20).unwrap();
        assert!(packed.zstd_bytes.len() < 400);
        let manifest = unpack_tree_manifest(&packed.zstd_bytes).unwrap();
        assert_eq!(manifest.path_to_blob.len(), 4);
        assert_eq!(manifest.path_to_blob["src/ir/git.rs"], vec![2u8; 20]);
        assert_eq!(manifest.blob_to_paths[&vec![1u8; 20]].len(), 2);
    }
}
