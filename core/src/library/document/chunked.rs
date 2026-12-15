use std::ops::Deref;

use crate::{
    chunking::{Chunker, ChunkerError},
    extension::{Comp, CompFingerprint},
    library::{
        Part, Text,
        document::cache::{Cache, ChunkCache, ChunkData},
    },
};

pub(crate) struct ChunkedInner<T, U> {
    pub(super) content: T,
    pub(super) cache: U,
}

impl<T, U: Deref<Target = ChunkCache>> ChunkedInner<T, U> {
    fn chunks_by_part<'a>(&'a self, part: &'a Part) -> impl Iterator<Item = Chunk<'a>> {
        self.cache.part(part.id()).iter().map(move |data| Chunk {
            source: part.content(),
            data,
        })
    }
}

pub struct Chunk<'a> {
    pub(super) source: &'a str,
    pub(super) data: &'a ChunkData,
}

impl<'a> Chunk<'a> {
    pub fn content(&self) -> &str {
        &self.source[self.data.range.clone()]
    }
}

pub(super) async fn chunked_text<'a>(
    text: &'a Text,
    cache: &'a mut Cache,
    chunker: &Comp<dyn Chunker>,
) -> Result<ChunkedInner<&'a Text, &'a mut ChunkCache>, ChunkerError> {
    let chunker_id = CompFingerprint::from(chunker);
    let cache = cache.chunks(chunker_id).await;
    cache.make_valid(text, chunker)?;
    Ok(ChunkedInner {
        content: text,
        cache,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{chunking::test_chunker::FixedSizeChunkerExtension, extension::TryIntoComp};

    fn validated_cache(text: &Text, chunk_size: usize) -> ChunkCache {
        let chunker: Comp<dyn Chunker> = TryIntoComp(FixedSizeChunkerExtension::new(chunk_size))
            .try_into()
            .unwrap();
        let mut cache = ChunkCache::default();
        cache.make_valid(text, &chunker).unwrap();
        cache
    }

    fn contents<'a>(chunks: impl Iterator<Item = Chunk<'a>>) -> Vec<String> {
        chunks.map(|c| c.content().to_string()).collect()
    }

    #[test]
    fn chunks_by_part_yields_chunks_of_requested_part() {
        let text: Text = [Part::new("a", "hello world"), Part::new("b", "xyz")]
            .into_iter()
            .collect();
        let cache = validated_cache(&text, 5);
        let inner = ChunkedInner {
            content: &text,
            cache: &cache,
        };

        let [a, b] = text.parts() else { unreachable!() };
        assert_eq!(
            contents(inner.chunks_by_part(a)),
            vec!["hello", " worl", "d"]
        );
        assert_eq!(contents(inner.chunks_by_part(b)), vec!["xyz"]);
    }
}
