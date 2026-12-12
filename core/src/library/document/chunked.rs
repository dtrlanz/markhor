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

impl<T, U: AsRef<ChunkCache>> ChunkedInner<T, U> {
    fn part_chunks(&self, part: &Part) -> impl Iterator<Item = Chunk<'_>> {
        todo!();
        std::iter::empty()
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
    cache.validate(text, chunker)?;
    Ok(ChunkedInner {
        content: text,
        cache,
    })
}
