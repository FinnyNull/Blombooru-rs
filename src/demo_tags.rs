//! Persistent per-media tags for the database-free local gallery. Keys are
//! content hashes so tags survive rescans, restarts and package replacements.

use crate::error::AppResult;
use crate::models::Tag;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub type TagMap = HashMap<String, Vec<Tag>>;

fn path(data_dir: &Path) -> PathBuf {
    data_dir.join("media_tags.json")
}

pub fn load(data_dir: &Path) -> TagMap {
    std::fs::read(path(data_dir))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<TagMap>(&bytes).ok())
        .unwrap_or_default()
}

pub fn save(data_dir: &Path, tags: &TagMap) -> AppResult<()> {
    std::fs::create_dir_all(data_dir)?;
    let target = path(data_dir);
    let temp = target.with_extension("json.tmp");
    std::fs::write(&temp, serde_json::to_vec_pretty(tags)?)?;
    std::fs::rename(temp, target)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags_round_trip_and_survive_a_reload() {
        let root = std::env::temp_dir().join(format!("blombooru-tags-{}", uuid::Uuid::new_v4()));
        let mut tags = TagMap::new();
        tags.insert(
            "abc123".into(),
            vec![Tag {
                id: 1,
                name: "solo".into(),
                category: "general".into(),
                rating: None,
                post_count: 0,
            }],
        );
        save(&root, &tags).unwrap();
        let loaded = load(&root);
        assert_eq!(loaded["abc123"][0].name, "solo");
        std::fs::remove_dir_all(root).unwrap();
    }
}
