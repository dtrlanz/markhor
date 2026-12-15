use std::{
    collections::{HashMap, HashSet},
    ops::Range,
};

use serde::{Deserialize, Serialize};
use tracing::debug;

use crate::{
    chunking::{Chunker, ChunkerError},
    embedding::Embedding,
    extension::Comp,
    library::{HashValue, Part, Text},
};

#[derive(Debug, Clone, Default)]
pub struct ChunkCache {
    /// Hash of the text this cache was last validated against; `None` if never validated.
    hash: Option<HashValue>,
    parts: HashMap<String, Vec<ChunkData>>,
}

impl ChunkCache {
    pub fn is_valid(&self, text: &Text) -> bool {
        self.hash == Some(text.hash())
    }

    pub(crate) fn part(&self, part_id: &str) -> &[ChunkData] {
        self.parts
            .get(part_id)
            .map(Vec::as_slice)
            .expect("ChunkCache should have been validated before accessing chunks")
    }

    pub(crate) fn make_valid<'a>(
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
                self.rechunk_part(part, chunker)?;
            }

            // Cached data is now valid
            self.hash = Some(text.hash());
        }
        Ok(())
    }

    fn retain_parts<'a>(&mut self, part_ids: impl IntoIterator<Item = &'a str>) {
        let part_ids: HashSet<_> = part_ids.into_iter().collect();
        self.parts
            .retain(|part_id, _| part_ids.contains(part_id.as_str()));
    }

    fn rechunk_part(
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
