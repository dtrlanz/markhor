use std::ops::Deref;

use crate::{
    chunking::{Chunker, ChunkerError},
    extension::{Comp, CompFingerprint},
    library::{
        Part, Text,
        document::cache::{Cache, ChunkCache, ChunkData},
    },
};

pub struct Chunked<'a, T> {
    pub(super) inner: ChunkedInner<T, &'a ChunkCache>,
}

impl<'a> Chunked<'a, &'a Text> {
    pub fn chunks(&'a self) -> impl Iterator<Item = Chunk<'a>> {
        self.inner
            .content
            .parts()
            .iter()
            .flat_map(move |part| self.inner.chunks_by_part(part))
    }

    pub fn part(&'a self, part_id: &str) -> Option<Chunked<'a, &'a Part>> {
        let part = self
            .inner
            .content
            .parts()
            .iter()
            .find(|p| p.id() == part_id)?;
        Some(Chunked {
            inner: ChunkedInner {
                content: part,
                cache: self.inner.cache,
            },
        })
    }

    pub fn parts(&'a self) -> impl Iterator<Item = Chunked<'a, &'a Part>> {
        self.inner.content.parts().iter().map(move |part| Chunked {
            inner: ChunkedInner {
                content: part,
                cache: self.inner.cache,
            },
        })
    }
}

impl<'a> Chunked<'a, &'a Part> {
    pub fn chunks(&'a self) -> impl Iterator<Item = Chunk<'a>> {
        self.inner.chunks_by_part(self.inner.content)
    }
}

pub struct ChunkedMut<'a, T> {
    pub(super) inner: ChunkedInner<T, &'a mut ChunkCache>,
}

impl<'a> ChunkedMut<'a, &'a Text> {
    pub fn chunks(&'a self) -> impl Iterator<Item = Chunk<'a>> {
        self.inner
            .content
            .parts()
            .iter()
            .flat_map(move |part| self.inner.chunks_by_part(part))
    }

    pub fn part(&'a mut self, part_id: &str) -> Option<ChunkedMut<'a, &'a Part>> {
        let part = self
            .inner
            .content
            .parts()
            .iter()
            .find(|p| p.id() == part_id)?;
        Some(ChunkedMut {
            inner: ChunkedInner {
                content: part,
                cache: self.inner.cache,
            },
        })
    }

    // Limitation: cannot give out multiple &mut ChunkCache at the same time,
    // so cannot iterate over parts mutably using this design
    //
    // pub fn parts(&'a mut self) -> impl Iterator<Item = ChunkedMut<'a, &'a Part>> {
    //     self.inner
    //         .content
    //         .parts()
    //         .iter()
    //         .map(move |part| ChunkedMut {
    //             inner: ChunkedInner {
    //                 content: part,
    //                 cache: self.inner.cache,
    //             },
    //         })
    // }
}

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
