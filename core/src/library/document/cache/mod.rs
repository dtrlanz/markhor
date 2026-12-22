use std::{
    collections::{HashMap, hash_map::Entry},
    path::{Path, PathBuf},
};

use crate::{
    chunking::Chunker,
    extension,
    library::{ATTACHMENTS_DIR, Collection},
};
pub(crate) use chunks::{ChunkCache, ChunkData};

mod chunks;

fn chunk_cache_path(cache_dir: &Path, chunker_alias: &str) -> PathBuf {
    cache_dir.join(format!(".{}.json", chunker_alias))
}

#[derive(Debug, Clone)]
pub(super) struct Cache {
    cache_dir: PathBuf,
    chunks: HashMap<extension::Id<dyn Chunker>, (PathBuf, ChunkCache)>,
}

impl Cache {
    pub async fn new(doc_path: &Path, collection: &Collection) -> Self {
        let cache_dir = if !collection.is_persistent().await || true {
            //     .../collection/doc.md
            doc_path
                // .../collection/attachments
                .with_file_name(ATTACHMENTS_DIR)
                // .../collection/attachments/doc.md
                .join(doc_path.file_name().unwrap())
        } else {
            unimplemented!("Configurable cache directory not implemented yet")
        };
        Cache::with_cache_dir(cache_dir)
    }

    fn with_cache_dir(cache_dir: PathBuf) -> Self {
        Self {
            cache_dir,
            chunks: HashMap::new(),
        }
    }

    pub async fn chunks(&mut self, chunker_id: extension::Id<dyn Chunker>) -> &mut ChunkCache {
        let cache_dir = &*self.cache_dir;

        match self.chunks.entry(chunker_id) {
            Entry::Occupied(entry) => &mut entry.into_mut().1,
            Entry::Vacant(entry) => {
                let chunker_id = entry.key();
                todo!(
                    "Look for cache file & load or create new for chunker_id: {:?}",
                    chunker_id
                );
            }
        }
    }

    pub async fn save(&self) -> Result<(), std::io::Error> {
        for (chunker_id, (path, chunk_cache)) in &self.chunks {
            todo!();
        }
        Ok(())
    }

    pub async fn save_and_free(mut self) -> Result<(), std::io::Error> {
        self.save().await?;
        self.chunks.clear();
        Ok(())
    }
}
