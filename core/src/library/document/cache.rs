use std::{
    collections::{HashMap, hash_map::Entry},
    ops::Range,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::{
    embedding::Embedding,
    extension::CompFingerprint,
    library::{ATTACHMENTS_DIR, Collection, DocumentMetadata, HashValue, collection},
};

#[derive(Debug, Clone)]
pub(super) struct Cache {
    cache_dir: PathBuf,
    chunks: HashMap<CompFingerprint, ChunkCache>,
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

    pub async fn chunks(&mut self, chunker_id: CompFingerprint) -> &mut ChunkCache {
        let cache_file_path = self.chunk_cache_path(&chunker_id);
        match self.chunks.entry(chunker_id) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                todo!(
                    "Load chunk cache from disk for chunker_id: {:?}",
                    entry.key()
                );
            }
        }
    }

    fn chunk_cache_path(&self, chunker_id: &CompFingerprint) -> PathBuf {
        self.cache_dir
            // TODO: fix id formatting
            .join(format!(".chunks_{:?}.yaml", chunker_id))
    }

    pub async fn save(&self) -> Result<(), std::io::Error> {
        for (chunker_id, chunk_cache) in &self.chunks {
            let cache_file_path = self.chunk_cache_path(&chunker_id);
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

#[derive(Debug, Clone)]
pub struct ChunkCache {
    parts: HashMap<String, Vec<ChunkData>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ChunkData {
    pub(crate) range: Range<usize>,
    pub(crate) hash: HashValue,
    pub(crate) embeddings: HashMap<String, Embedding>,
}
