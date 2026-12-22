use sha2::{Digest, Sha256};
use std::{collections::HashMap, sync::OnceLock};

use tracing::{debug, info, instrument, trace, warn};

use crate::{
    chunking::{Chunker, ChunkerError},
    extension::Comp,
    library::{HashValue, document::chunks::ChunkCache},
    markdown::{ToMarkdown, WITH_MILESTONES, WITHOUT_XML},
};

use super::cache::{self, ChunkData};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct TextData {
    hash: OnceLock<HashValue>,
    parts: Vec<PartData>,
}

impl TextData {
    pub fn new() -> Self {
        Self {
            hash: OnceLock::new(),
            parts: Vec::new(),
        }
    }

    pub(super) fn view(&self) -> Text<'_> {
        Text {
            data: self,
            chunks: (),
        }
    }

    pub(super) fn view_mut(&mut self) -> TextMut<'_> {
        TextMut { data: self }
    }

    pub fn hash(&self) -> HashValue {
        self.hash
            .get_or_init(|| {
                let mut hasher = Sha256::new();
                for part in &self.parts {
                    hasher.update(part.id.as_bytes());
                    hasher.update(part.content.as_bytes());
                }
                HashValue {
                    value: hasher.finalize().into(),
                }
            })
            .clone()
    }

    pub(crate) fn parts(&self) -> impl ExactSizeIterator<Item = Part<'_>> {
        self.parts.iter().map(|data| Part { data, chunks: () })
    }

    pub(crate) fn part_data(&self) -> &[PartData] {
        &self.parts
    }

    pub fn parts_mut(&mut self) -> &mut [PartData] {
        // Text may change, so invalidate the hash
        self.hash = OnceLock::new();
        &mut self.parts
    }

    pub fn push_part(&mut self, id: impl Into<String>, content: impl Into<String>) {
        // Ensure unique id
        let id = id.into();
        if self.parts.iter().any(|p| p.id == id) {
            // TODO: Handle duplicate part id error more robustly
            warn!("Duplicate text part id '{}', skipping", id);
            return;
        }

        // Text changed, so invalidate the hash
        self.hash = OnceLock::new();
        self.parts.push(PartData::new(id, content));
    }

    pub(crate) fn import(&mut self, source_str: Option<&str>, keyword: Option<&str>) {
        // Invalidate hash
        self.hash = OnceLock::new();

        match (source_str, keyword) {
            // Text only has one part
            (Some(text), None) => {
                self.parts = vec![PartData {
                    id: String::new(),
                    content: text.to_string(),
                }];
            }
            // Text has multiple parts divided by XML milestones
            (Some(text), Some(_parts)) => {
                self.parts.clear();
                for r in text.to_markdown(WITH_MILESTONES).regions() {
                    if &*r.unit == "part" {
                        // Use milestone's value (n=...) as part id
                        let id = r.value.to_string();
                        if self.parts.iter().any(|part| part.id == id) {
                            warn!("Duplicate text part id '{}', skipping", id);
                            continue;
                        }
                        // `export` writes a newline after each milestone and after each part.
                        let content = r.content();
                        let content = content.strip_prefix('\n').unwrap_or(content);
                        let content = content.strip_suffix('\n').unwrap_or(content);
                        self.parts.push(PartData {
                            id,
                            content: content.to_string(),
                        });
                    }
                }
            }
            // No text
            (None, _) => {
                self.parts.clear();
            }
        }
    }

    pub(crate) fn export(&self, keyword: &mut Option<String>) -> Option<String> {
        if self.parts.is_empty() {
            *keyword = None;
            None
        } else if self.parts.len() == 1 && self.parts[0].id.is_empty() {
            *keyword = None;
            Some(self.parts[0].content.clone())
        } else {
            // Milestones are present, so `import` must split them back into parts.
            *keyword = Some("".to_string());
            let mut text = String::new();
            for PartData { id, content } in self.parts.iter() {
                text.push_str(
                    content
                        .to_markdown(WITHOUT_XML)
                        .prepend_milestone("part".into(), id, vec![])
                        .as_ref(),
                );
                text.push_str("\n");
            }
            Some(text)
        }
    }
}

impl FromIterator<PartData> for TextData {
    fn from_iter<T: IntoIterator<Item = PartData>>(iter: T) -> Self {
        let mut text = TextData::new();
        text.parts = iter.into_iter().collect();
        text
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub(crate) struct PartData {
    id: String,
    content: String,
}

impl PartData {
    pub fn new(id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            content: content.into(),
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn content(&self) -> &str {
        &self.content
    }

    pub fn content_mut(&mut self) -> &mut String {
        &mut self.content
    }

    #[instrument(skip(self, chunker, cached_chunks))]
    pub(crate) fn validate_cached_chunks(
        &self,
        chunker: &Comp<dyn Chunker>,
        cached_chunks: &mut Vec<ChunkCache>,
    ) -> Result<(), ChunkerError> {
        let chunks = chunker.chunk(&self.content)?;
        debug!(
            "Generated {} chunks for text part '{}'",
            chunks.len(),
            self.id
        );
        cached_chunks.truncate(chunks.len());
        for (idx, text_range) in chunks.into_iter().enumerate() {
            let chunk_text = &self.content[text_range.clone()];
            let hash = HashValue::from(chunk_text);
            if idx < cached_chunks.len() {
                // Chunk has been cached before; check equality
                if cached_chunks[idx].text_range != text_range || cached_chunks[idx].hash != hash {
                    // Cache is outdated, update & drop invalid embeddings
                    cached_chunks[idx] = ChunkCache {
                        text_range,
                        hash,
                        embeddings: HashMap::new(),
                    };
                }
            } else {
                // New chunk, add to cache
                cached_chunks.push(ChunkCache {
                    text_range,
                    hash,
                    embeddings: HashMap::new(),
                });
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Text<'a, C = ()> {
    data: &'a TextData,
    chunks: C,
}

impl<'a, C> Text<'a, C> {
    pub fn hash(&self) -> HashValue {
        self.data.hash()
    }

    pub(crate) fn export(&self, keyword: &mut Option<String>) -> Option<String> {
        self.data.export(keyword)
    }
}

impl<'a> Text<'a> {
    pub fn parts(&self) -> impl ExactSizeIterator<Item = Part<'a>> {
        self.data.parts()
    }

    pub(crate) fn with_chunks(
        self,
        chunk_cache: &'a mut cache::ChunkCache,
        chunker: &Comp<dyn Chunker>,
    ) -> Result<Text<'a, &'a mut cache::ChunkCache>, ChunkerError> {
        chunk_cache.make_valid(&self, chunker)?;
        Ok(Text {
            data: self.data,
            chunks: chunk_cache,
        })
    }

    /// Returns `None` if `chunk_cache` was not validated against the current text.
    pub(crate) fn with_loaded_chunks(
        self,
        chunk_cache: &'a cache::ChunkCache,
    ) -> Option<Text<'a, &'a cache::ChunkCache>> {
        chunk_cache.is_valid(&self).then_some(Text {
            data: self.data,
            chunks: chunk_cache,
        })
    }
}

impl<'a> Text<'a, &'a cache::ChunkCache> {
    pub fn chunks(&self) -> impl Iterator<Item = ChunkRef<'_>> {
        self.parts().flat_map(|part| part.chunks())
    }

    pub fn part(&self, part_id: &str) -> Option<Part<'_, &[ChunkData]>> {
        self.parts().find(|part| part.id() == part_id)
    }

    pub fn parts(&self) -> impl ExactSizeIterator<Item = Part<'_, &[ChunkData]>> {
        let chunk_cache: &cache::ChunkCache = self.chunks;
        self.data.parts.iter().map(move |data| Part {
            data,
            chunks: chunk_cache.part(data.id()),
        })
    }
}

impl<'a> Text<'a, &'a mut cache::ChunkCache> {
    pub fn chunks(&self) -> impl Iterator<Item = ChunkRef<'_>> {
        self.parts().flat_map(|part| part.chunks())
    }

    pub fn part(&self, part_id: &str) -> Option<Part<'_, &[ChunkData]>> {
        self.parts().find(|part| part.id() == part_id)
    }

    pub fn parts(&self) -> impl ExactSizeIterator<Item = Part<'_, &[ChunkData]>> {
        let chunk_cache: &cache::ChunkCache = &*self.chunks;
        self.data.parts.iter().map(move |data| Part {
            data,
            chunks: chunk_cache.part(data.id()),
        })
    }

    pub fn parts_mut(&mut self) -> impl Iterator<Item = Part<'_, &mut [ChunkData]>> {
        let data = self.data;
        let (chunks, index) = self.chunks.chunks_and_index_mut();
        let mut rest = chunks;
        let mut offset = 0;
        data.parts.iter().map(move |part| {
            let range = index
                .get(part.id())
                .cloned()
                .expect("text part should have been chunked");
            debug_assert_eq!(
                range.start, offset,
                "chunks must be stored in text-part order"
            );
            offset = range.end;
            let (head, tail) = std::mem::take(&mut rest).split_at_mut(range.len());
            rest = tail;
            Part {
                data: part,
                chunks: head,
            }
        })
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Part<'a, C = ()> {
    data: &'a PartData,
    chunks: C,
}

impl<'a, C> Part<'a, C> {
    pub fn id(&self) -> &'a str {
        self.data.id()
    }

    pub fn content(&self) -> &'a str {
        self.data.content()
    }
}

#[derive(Debug)]
pub struct TextMut<'a> {
    data: &'a mut TextData,
}

impl TextMut<'_> {
    pub fn hash(&self) -> HashValue {
        self.data.hash()
    }

    pub fn push_part(&mut self, id: impl Into<String>, content: impl Into<String>) {
        self.data.push_part(id, content);
    }

    pub fn parts_mut(&mut self) -> impl ExactSizeIterator<Item = PartMut<'_>> {
        // Parts may be mutated through the returned views, so invalidate the hash
        self.data.hash = OnceLock::new();
        self.data.parts.iter_mut().map(|data| PartMut { data })
    }
}

#[derive(Debug)]
pub struct PartMut<'a> {
    data: &'a mut PartData,
}

impl PartMut<'_> {
    pub fn id(&self) -> &str {
        self.data.id()
    }

    pub fn content(&self) -> &str {
        self.data.content()
    }

    pub fn content_mut(&mut self) -> &mut String {
        self.data.content_mut()
    }
}

impl<'a> Part<'a, &'a [ChunkData]> {
    pub fn chunks(&self) -> impl Iterator<Item = ChunkRef<'a>> + use<'a> {
        chunk_refs(self.data.content(), self.chunks)
    }

    pub fn chunk(&self, idx: usize) -> Option<ChunkRef<'a>> {
        self.chunks.get(idx).map(|data| ChunkRef {
            source: self.content(),
            data,
        })
    }
}

impl<'a> Part<'a, &'a mut [ChunkData]> {
    pub fn chunks(&self) -> impl Iterator<Item = ChunkRef<'_>> {
        chunk_refs(self.data.content(), &*self.chunks)
    }

    pub fn chunks_mut(&mut self) -> &mut [ChunkData] {
        &mut *self.chunks
    }
}

fn chunk_refs<'a>(source: &'a str, chunks: &'a [ChunkData]) -> impl Iterator<Item = ChunkRef<'a>> {
    chunks.iter().map(move |data| ChunkRef { source, data })
}

#[derive(Debug, Clone, Copy)]
pub struct ChunkRef<'a> {
    source: &'a str,
    data: &'a ChunkData,
}

impl ChunkRef<'_> {
    pub fn content(&self) -> &str {
        &self.source[self.data.range.clone()]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        chunking::test_chunker::FixedSizeChunkerExtension,
        embedding::Embedding,
        extension::{Id, TryIntoComp},
    };

    fn chunker() -> Comp<dyn Chunker> {
        TryIntoComp(FixedSizeChunkerExtension::new(5))
            .try_into()
            .unwrap()
    }

    fn empty_cache() -> cache::ChunkCache {
        cache::ChunkCache::new(&Id::from(&chunker()))
    }

    fn sample_text() -> TextData {
        [PartData::new("a", "hello world"), PartData::new("b", "xyz")]
            .into_iter()
            .collect()
    }

    fn contents<'a>(chunks: impl Iterator<Item = ChunkRef<'a>>) -> Vec<String> {
        chunks.map(|c| c.content().to_string()).collect()
    }

    #[test]
    fn read_only_view_yields_chunks_of_validated_cache() {
        let text = sample_text();
        let mut cache = empty_cache();
        cache.make_valid(&text.view(), &chunker()).unwrap();
        let view = Text {
            data: &text,
            chunks: &cache,
        };

        assert_eq!(contents(view.chunks()), vec!["hello", " worl", "d", "xyz"]);
        assert_eq!(
            contents(view.part("a").unwrap().chunks()),
            vec!["hello", " worl", "d"]
        );
        assert!(view.part("missing").is_none());
    }

    #[test]
    fn part_chunk_returns_chunk_by_index_or_none_past_end() {
        let text = sample_text();
        let mut cache = empty_cache();
        cache.make_valid(&text.view(), &chunker()).unwrap();
        let view = Text {
            data: &text,
            chunks: &cache,
        };
        let part_b = view.part("b").unwrap();

        assert_eq!(part_b.chunk(0).unwrap().content(), "xyz");
        assert!(part_b.chunk(1).is_none());
    }

    #[test]
    fn part_view_yields_only_that_parts_chunks() {
        let text = sample_text();
        let mut cache = empty_cache();
        let view = text.view().with_chunks(&mut cache, &chunker()).unwrap();

        assert_eq!(contents(view.chunks()), vec!["hello", " worl", "d", "xyz"]);
        assert_eq!(
            contents(view.part("a").unwrap().chunks()),
            vec!["hello", " worl", "d"]
        );
        assert_eq!(contents(view.part("b").unwrap().chunks()), vec!["xyz"]);
        assert!(view.part("missing").is_none());
    }

    #[test]
    fn parts_mut_yields_each_part_with_its_own_chunks_in_text_order() {
        let text = sample_text();
        let mut cache = empty_cache();
        let mut view = text.view().with_chunks(&mut cache, &chunker()).unwrap();

        let seen: Vec<(String, Vec<String>)> = view
            .parts_mut()
            .map(|part| (part.id().to_string(), contents(part.chunks())))
            .collect();

        assert_eq!(
            seen,
            vec![
                (
                    "a".to_string(),
                    vec!["hello".to_string(), " worl".to_string(), "d".to_string()]
                ),
                ("b".to_string(), vec!["xyz".to_string()]),
            ]
        );
    }

    #[test]
    fn mutating_one_part_does_not_touch_its_neighbours() {
        let text = sample_text();
        let mut cache = empty_cache();
        let embedder_id = crate::embedding::test_utils::test_embedder_id();
        {
            let mut view = text.view().with_chunks(&mut cache, &chunker()).unwrap();
            for mut part in view.parts_mut() {
                if part.id() == "b" {
                    part.chunks_mut()[0].set_embedding(&embedder_id, Embedding(vec![1.0]));
                }
            }
        }

        assert!(
            cache
                .part("a")
                .iter()
                .all(|c| c.embedding(&embedder_id).is_none())
        );
        assert!(cache.part("b")[0].embedding(&embedder_id).is_some());
    }

    #[test]
    fn mutating_part_content_via_text_mut_invalidates_hash() {
        let mut text = sample_text();
        let before = text.hash();

        {
            let mut view = text.view_mut();
            for mut part in view.parts_mut() {
                if part.id() == "a" {
                    part.content_mut().push_str("!");
                }
            }
        }

        assert_ne!(text.hash(), before);
        assert_eq!(text.part_data()[0].id(), "a");
        assert_eq!(text.part_data()[0].content(), "hello world!");
        assert_eq!(text.part_data()[1].content(), "xyz");
    }
}
