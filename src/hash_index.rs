//! Cached, parallel SHA-256 hashing for media files.
//!
//! Hashing every file on every scan is the expensive part of "scan for new
//! media" and "relink". The index remembers `(size, mtime) -> hash`, so a
//! rescan only reads files that actually changed.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Semaphore;

const CACHE_FILE: &str = "hash_index.json";
const MAX_PARALLEL_HASHES: usize = 8;
const HASH_BUFFER: usize = 256 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    pub size: u64,
    pub mtime: i64,
    pub hash: String,
}

/// `(size, mtime_nanos) -> sha256` cache, keyed by path relative to the media
/// root so it survives restarts and directory moves.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct HashIndex {
    #[serde(default)]
    entries: HashMap<String, Entry>,
}

impl HashIndex {
    pub fn load(data_dir: &Path) -> Self {
        let path = data_dir.join(CACHE_FILE);
        std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    /// Write atomically so a crash cannot leave a truncated index behind.
    pub fn save(&self, data_dir: &Path) {
        let path = data_dir.join(CACHE_FILE);
        let temporary = data_dir.join(format!("{CACHE_FILE}.tmp"));
        if let Ok(bytes) = serde_json::to_vec(self) {
            if std::fs::write(&temporary, bytes).is_ok() {
                let _ = std::fs::rename(&temporary, &path);
            }
        }
    }

    pub fn lookup(&self, relative: &str, size: u64, mtime: i64) -> Option<&str> {
        self.entries
            .get(relative)
            .filter(|entry| entry.size == size && entry.mtime == mtime)
            .map(|entry| entry.hash.as_str())
    }

    pub fn insert(&mut self, relative: String, size: u64, mtime: i64, hash: String) {
        self.entries.insert(relative, Entry { size, mtime, hash });
    }

    /// Drop entries for files that no longer exist, so the index cannot grow
    /// without bound when files are deleted.
    pub fn retain_seen(&mut self, seen: &HashSet<String>) {
        self.entries.retain(|relative, _| seen.contains(relative));
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

pub fn file_stamp(path: &Path) -> Option<(u64, i64)> {
    let metadata = std::fs::metadata(path).ok()?;
    let mtime = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos() as i64)
        .unwrap_or(0);
    Some((metadata.len(), mtime))
}

/// Files directly in `media/original` and recursively in its subfolders.
pub fn original_files(media_root: &Path) -> Vec<(String, PathBuf, u64, i64)> {
    let mut files = Vec::new();
    for entry in walkdir::WalkDir::new(media_root.join("original"))
        .into_iter()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_type().is_file())
    {
        let path = entry.path().to_path_buf();
        let Some((size, mtime)) = file_stamp(&path) else {
            continue;
        };
        let relative = path
            .strip_prefix(media_root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        files.push((relative, path, size, mtime));
    }
    files
}

pub fn sha256_file(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; HASH_BUFFER];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Hash many files with bounded parallelism, streaming each one instead of
/// reading it fully into memory. Files that cannot be read are skipped.
pub async fn sha256_many(items: Vec<(String, PathBuf)>) -> Vec<(String, String)> {
    let permits = Arc::new(Semaphore::new(MAX_PARALLEL_HASHES));
    let mut handles = Vec::with_capacity(items.len());
    for (relative, path) in items {
        let permits = permits.clone();
        handles.push(tokio::spawn(async move {
            let _permit = permits.acquire_owned().await.ok()?;
            tokio::task::spawn_blocking(move || {
                sha256_file(&path).ok().map(|hash| (relative, hash))
            })
            .await
            .ok()
            .flatten()
        }));
    }
    let mut results = Vec::new();
    for handle in handles {
        if let Ok(Some(value)) = handle.await {
            results.push(value);
        }
    }
    results
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_round_trip_and_stale_detection() {
        let dir = std::env::temp_dir().join(format!("bh-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.bin");
        std::fs::write(&file, b"hello").unwrap();
        let (size, mtime) = file_stamp(&file).unwrap();
        let hash = sha256_file(&file).unwrap();

        let mut index = HashIndex::load(&dir);
        assert!(index.lookup("media/a.bin", size, mtime).is_none());
        index.insert("media/a.bin".into(), size, mtime, hash.clone());
        index.save(&dir);

        let reloaded = HashIndex::load(&dir);
        assert_eq!(
            reloaded.lookup("media/a.bin", size, mtime),
            Some(hash.as_str())
        );
        assert!(reloaded.lookup("media/a.bin", size + 1, mtime).is_none());

        // A same-size rewrite with a different mtime must miss the cache.
        std::fs::write(&file, b"world").unwrap();
        let (size2, mtime2) = file_stamp(&file).unwrap();
        assert_eq!(size, size2);
        assert_ne!(mtime, mtime2);

        let mut seen = HashSet::new();
        seen.insert("media/a.bin".to_string());
        let mut index = reloaded;
        index.retain_seen(&seen);
        assert_eq!(index.len(), 1);
        index.retain_seen(&HashSet::new());
        assert!(index.is_empty());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn original_files_includes_root_and_nested() {
        let dir = std::env::temp_dir().join(format!("bh-{}", uuid::Uuid::new_v4()));
        let media_root = dir.join("media");
        let original = media_root.join("original");
        std::fs::create_dir_all(original.join("Images/album")).unwrap();
        std::fs::create_dir_all(original.join("Video")).unwrap();
        std::fs::write(original.join("root.png"), b"root").unwrap();
        std::fs::write(original.join("Images/album/nested.jpg"), b"nested").unwrap();
        std::fs::write(original.join("Video/clip.mp4"), b"clip").unwrap();

        let mut relatives = original_files(&media_root)
            .into_iter()
            .map(|(relative, ..)| relative)
            .collect::<Vec<_>>();
        relatives.sort();
        assert_eq!(
            relatives,
            vec![
                "original/Images/album/nested.jpg",
                "original/Video/clip.mp4",
                "original/root.png"
            ]
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn parallel_hash_matches_sha256() {
        let dir = std::env::temp_dir().join(format!("bh-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut items = Vec::new();
        for index in 0..12 {
            let path = dir.join(format!("{index}.bin"));
            std::fs::write(&path, vec![index as u8; 2048]).unwrap();
            items.push((format!("f{index}"), path));
        }
        let mut hashed = sha256_many(items.clone()).await;
        hashed.sort();
        assert_eq!(hashed.len(), items.len());
        for (relative, hash) in &hashed {
            let expected = sha256_file(&dir.join(relative.replace('f', "") + ".bin")).unwrap();
            assert_eq!(hash, &expected);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
