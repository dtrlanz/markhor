use std::{collections::HashMap, ops::Range};

use serde::{Deserialize, Serialize};
use tracing::debug;

use crate::{
    chunking::{Chunker, ChunkerError},
    embedding::{Embedding, EmbeddingModel},
    extension::{Comp, Id},
    library::{HashValue, Text},
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChunkCache {
    /// Hashed alias of the chunker that produced this cache.
    chunker: String,
    /// Hash of the text this cache was last validated against; `None` if never validated.
    hash: Option<HashValue>,
    /// Chunks of all text parts, stored contiguously in text-part order.
    chunks: Vec<ChunkData>,
    /// Range of each text part's chunks within `chunks`.
    parts: HashMap<String, Range<usize>>,
}

impl ChunkCache {
    pub(in crate::library::document) fn new(chunker_id: &Id<dyn Chunker>) -> Self {
        Self {
            chunker: chunker_id.hashed_alias(),
            hash: None,
            chunks: Vec::new(),
            parts: HashMap::new(),
        }
    }

    pub(in crate::library::document) fn is_for(&self, chunker_id: &Id<dyn Chunker>) -> bool {
        self.chunker == chunker_id.hashed_alias()
    }

    pub fn is_valid(&self, text: &Text) -> bool {
        self.hash == Some(text.hash())
    }

    pub(crate) fn part(&self, part_id: &str) -> &[ChunkData] {
        let range = self
            .parts
            .get(part_id)
            .expect("ChunkCache should have been validated before accessing chunks");
        &self.chunks[range.clone()]
    }

    pub(crate) fn chunks_and_index(&self) -> (&[ChunkData], &HashMap<String, Range<usize>>) {
        (self.chunks.as_slice(), &self.parts)
    }

    pub(crate) fn chunks_and_index_mut(
        &mut self,
    ) -> (&mut [ChunkData], &HashMap<String, Range<usize>>) {
        (self.chunks.as_mut_slice(), &self.parts)
    }

    pub(crate) fn make_valid(
        &mut self,
        text: &Text,
        chunker: &Comp<dyn Chunker>,
    ) -> Result<(), ChunkerError> {
        if self.is_valid(text) {
            return Ok(());
        }

        // Chunk everything before modifying the cache, so a chunker error
        // leaves it untouched
        let mut new_ranges = Vec::with_capacity(text.parts().len());
        for part in text.parts() {
            let ranges = chunker.chunk(&part.content())?;
            debug!(
                "Generated {} chunks for text part '{}'",
                ranges.len(),
                part.id()
            );
            new_ranges.push(ranges);
        }

        // Rebuild the flat chunk list, moving over cached chunks whose range
        // and hash are unchanged so their embeddings are kept. Chunks of
        // deleted parts are not carried over.
        let mut old_chunks: Vec<Option<ChunkData>> = std::mem::take(&mut self.chunks)
            .into_iter()
            .map(Some)
            .collect();
        let old_parts = std::mem::take(&mut self.parts);

        let mut chunks = Vec::new();
        let mut parts = HashMap::with_capacity(text.parts().len());
        for (part, ranges) in text.parts().zip(new_ranges) {
            let content = part.content();
            let old_range = old_parts.get(part.id()).cloned().unwrap_or(0..0);
            let old_part_chunks = &mut old_chunks[old_range];

            let start = chunks.len();
            for (idx, range) in ranges.into_iter().enumerate() {
                let hash = HashValue::from(&content[range.clone()]);
                let reused = old_part_chunks
                    .get_mut(idx)
                    .and_then(Option::take)
                    .filter(|c| c.range == range && c.hash == hash);
                chunks.push(reused.unwrap_or_else(|| ChunkData::new(range, hash)));
            }
            parts.insert(part.id().to_string(), start..chunks.len());
        }

        self.chunks = chunks;
        self.parts = parts;
        self.hash = Some(text.hash());
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChunkData {
    range: Range<usize>,
    hash: HashValue,
    /// Embeddings keyed by the hashed alias of the embedding model.
    embeddings: HashMap<String, Embedding>,
}

impl ChunkData {
    fn new(range: Range<usize>, hash: HashValue) -> Self {
        Self {
            range,
            hash,
            embeddings: HashMap::new(),
        }
    }

    pub(crate) fn range(&self) -> &Range<usize> {
        &self.range
    }

    pub(crate) fn hash(&self) -> &HashValue {
        &self.hash
    }

    pub(crate) fn embedding(&self, embedder_id: &Id<dyn EmbeddingModel>) -> Option<&Embedding> {
        self.embeddings.get(&embedder_id.hashed_alias())
    }

    pub(crate) fn set_embedding(
        &mut self,
        embedder_id: &Id<dyn EmbeddingModel>,
        embedding: Embedding,
    ) {
        self.embeddings
            .insert(embedder_id.hashed_alias(), embedding);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        chunking::test_chunker::FixedSizeChunkerExtension,
        embedding::test_utils::test_embedder_id,
        extension::TryIntoComp,
        library::document::text::{PartData, TextData},
    };

    fn chunker() -> Comp<dyn Chunker> {
        TryIntoComp(FixedSizeChunkerExtension::new(5))
            .try_into()
            .unwrap()
    }

    fn empty_cache() -> ChunkCache {
        ChunkCache::new(&Id::from(&chunker()))
    }

    fn text_data(parts: &[(&str, &str)]) -> TextData {
        parts
            .iter()
            .map(|(id, content)| PartData::new(*id, *content))
            .collect()
    }

    fn cache_for(text: &Text) -> ChunkCache {
        let mut cache = empty_cache();
        cache.make_valid(text, &chunker()).unwrap();
        cache
    }

    fn tag(cache: &mut ChunkCache, part_id: &str, idx: usize) {
        let range = cache.parts[part_id].clone();
        cache.chunks[range.start + idx].set_embedding(&test_embedder_id(), Embedding(vec![1.0]));
    }

    fn is_tagged(cache: &ChunkCache, part_id: &str, idx: usize) -> bool {
        cache.part(part_id)[idx]
            .embedding(&test_embedder_id())
            .is_some()
    }

    fn contents(text: &Text, cache: &ChunkCache, part_id: &str) -> Vec<String> {
        let source = text
            .parts()
            .find(|p| p.id() == part_id)
            .unwrap()
            .content()
            .to_string();
        cache
            .part(part_id)
            .iter()
            .map(|c| source[c.range.clone()].to_string())
            .collect()
    }

    #[test]
    fn edit_to_one_part_keeps_embeddings_of_other_parts() {
        let original = text_data(&[("a", "hello world"), ("b", "xyz")]);
        let mut cache = cache_for(&original.view());
        tag(&mut cache, "b", 0);

        let edited = text_data(&[("a", "hello there"), ("b", "xyz")]);
        cache.make_valid(&edited.view(), &chunker()).unwrap();

        assert_eq!(contents(&edited.view(), &cache, "b"), vec!["xyz"]);
        assert!(is_tagged(&cache, "b", 0));
    }

    #[test]
    fn changed_chunk_is_reset_while_unchanged_neighbours_keep_embeddings() {
        let original = text_data(&[("a", "aaaaabbbbb")]);
        let mut cache = cache_for(&original.view());
        tag(&mut cache, "a", 0);
        tag(&mut cache, "a", 1);

        let edited = text_data(&[("a", "aaaaaccccc")]);
        cache.make_valid(&edited.view(), &chunker()).unwrap();

        assert_eq!(
            contents(&edited.view(), &cache, "a"),
            vec!["aaaaa", "ccccc"]
        );
        assert!(is_tagged(&cache, "a", 0));
        assert!(!is_tagged(&cache, "a", 1));
    }

    #[test]
    fn resizing_a_part_does_not_disturb_neighbouring_parts() {
        let original = text_data(&[("a", "hello world"), ("b", "xyz")]);
        let mut cache = cache_for(&original.view());
        tag(&mut cache, "a", 0);
        tag(&mut cache, "b", 0);

        let grown = text_data(&[("a", "hello world again"), ("b", "xyz")]);
        cache.make_valid(&grown.view(), &chunker()).unwrap();
        assert_eq!(
            contents(&grown.view(), &cache, "a"),
            vec!["hello", " worl", "d aga", "in"]
        );
        assert!(is_tagged(&cache, "a", 0));
        assert_eq!(contents(&grown.view(), &cache, "b"), vec!["xyz"]);
        assert!(is_tagged(&cache, "b", 0));

        let shrunk = text_data(&[("a", "hi"), ("b", "xyz")]);
        cache.make_valid(&shrunk.view(), &chunker()).unwrap();
        assert_eq!(contents(&shrunk.view(), &cache, "a"), vec!["hi"]);
        assert_eq!(contents(&shrunk.view(), &cache, "b"), vec!["xyz"]);
        assert!(is_tagged(&cache, "b", 0));
    }

    #[test]
    fn removed_part_is_dropped_and_remaining_parts_stay_correct() {
        let original = text_data(&[("a", "hello"), ("b", "world!"), ("c", "xyz")]);
        let mut cache = cache_for(&original.view());
        tag(&mut cache, "c", 0);

        let edited = text_data(&[("a", "hello"), ("c", "xyz")]);
        cache.make_valid(&edited.view(), &chunker()).unwrap();

        assert!(!cache.parts.contains_key("b"));
        assert_eq!(contents(&edited.view(), &cache, "a"), vec!["hello"]);
        assert_eq!(contents(&edited.view(), &cache, "c"), vec!["xyz"]);
        assert!(is_tagged(&cache, "c", 0));
    }
}
