use std::{
    collections::{HashMap, HashSet, hash_map::Entry},
    ops::Range,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use tracing::debug;

use crate::{
    chunking::{Chunker, ChunkerError},
    embedding::Embedding,
    extension::{Comp, CompFingerprint},
    library::{ATTACHMENTS_DIR, Collection, DocumentMetadata, HashValue, Part, Text, collection},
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
    hash: HashValue,
    parts: HashMap<String, Vec<ChunkData>>,
}

impl ChunkCache {
    pub fn is_valid(&self, text: &Text) -> bool {
        self.hash == text.hash()
    }

    pub(super) fn validate<'a>(
        &mut self,
        text: &'a Text,
        chunker: &Comp<dyn Chunker>,
    ) -> Result<(), ChunkerError> {
        if !self.is_valid(text) {
            // Delete cache for any text parts that no longer exist
            self.retain_parts(text.parts().iter().map(|p| p.id()));

            // Re-chunk existing text parts, retaining data only for unchanged
            // chunks
            for part in text.parts() {
                self.rechunk_part(part, chunker);
            }

            // Cached data is now valid
            self.hash = text.hash();
        }
        Ok(())
    }

    pub(super) fn retain_parts<'a>(&mut self, part_ids: impl IntoIterator<Item = &'a str>) {
        let part_ids: HashSet<_> = part_ids.into_iter().collect();
        self.parts
            .retain(|part_id, _| part_ids.contains(part_id.as_str()));
    }

    pub(super) fn rechunk_part(
        &mut self,
        part: &Part,
        chunker: &Comp<dyn Chunker>,
    ) -> Result<(), ChunkerError> {
        let chunks = chunker.chunk(&part.content())?;
        debug!(
            "Generated {} chunks for text part '{}'",
            chunks.len(),
            part.id()
        );
        let mut cached_chunks = self
            .parts
            .entry(part.id().into())
            .and_modify(|vec| vec.truncate(chunks.len()))
            .or_insert_with(|| Vec::with_capacity(chunks.len()));

        for (idx, range) in chunks.into_iter().enumerate() {
            let chunk_text = &part.content()[range.clone()];
            let hash = HashValue::from(chunk_text);
            if idx < cached_chunks.len() {
                // Chunk has been cached before; check equality
                if cached_chunks[idx].range != range || cached_chunks[idx].hash != hash {
                    // Cache is outdated, update & drop invalid embeddings
                    cached_chunks[idx] = ChunkData::new(range, hash);
                }
            } else {
                // New chunk, add to cache
                cached_chunks.push(ChunkData::new(range, hash));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ChunkData {
    pub(crate) range: Range<usize>,
    pub(crate) hash: HashValue,
    pub(crate) embeddings: HashMap<String, Embedding>,
}

impl ChunkData {
    pub fn new(range: Range<usize>, hash: HashValue) -> Self {
        Self {
            range,
            hash,
            embeddings: HashMap::new(),
        }
    }
}
