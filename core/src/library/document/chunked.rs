use std::{
    collections::HashMap,
    ops::{Deref, Range},
};

use crate::{
    chunking::{Chunker, ChunkerError},
    extension::{Comp, CompFingerprint},
    library::{
        Part, Text,
        document::cache::{Cache, ChunkData},
    },
};

pub struct Chunked<'a, T> {
    pub(super) inner: ChunkedInner<'a, T, &'a [ChunkData]>,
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
                chunks: &self.inner.chunks[self.inner.part_range(part)],
                index: self.inner.index,
            },
        })
    }

    pub fn parts(&'a self) -> impl Iterator<Item = Chunked<'a, &'a Part>> {
        self.inner.content.parts().iter().map(move |part| Chunked {
            inner: ChunkedInner {
                content: part,
                chunks: &self.inner.chunks[self.inner.part_range(part)],
                index: self.inner.index,
            },
        })
    }
}

impl<'a> Chunked<'a, &'a Part> {
    pub fn chunks(&'a self) -> impl Iterator<Item = Chunk<'a>> {
        chunk_views(self.inner.chunks, self.inner.content.content())
    }
}

pub struct ChunkedMut<'a, T> {
    pub(super) inner: ChunkedInner<'a, T, &'a mut [ChunkData]>,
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
        let range = self.inner.part_range(part);
        Some(ChunkedMut {
            inner: ChunkedInner {
                content: part,
                chunks: &mut self.inner.chunks[range],
                index: self.inner.index,
            },
        })
    }

    pub fn parts_mut(&'a mut self) -> impl Iterator<Item = ChunkedMut<'a, &'a Part>> {
        let text: &'a Text = self.inner.content;
        let index = self.inner.index;
        let mut rest = std::mem::take(&mut self.inner.chunks);
        let mut offset = 0;
        text.parts().iter().map(move |part| {
            let range = index
                .get(part.id())
                .cloned()
                .expect("text part should have been chunked");
            debug_assert_eq!(
                range.start, offset,
                "chunks must be stored in text-part order"
            );
            offset = range.end;
            let (chunks, tail) = std::mem::take(&mut rest).split_at_mut(range.len());
            rest = tail;
            ChunkedMut {
                inner: ChunkedInner {
                    content: part,
                    chunks,
                    index,
                },
            }
        })
    }
}

impl<'a> ChunkedMut<'a, &'a Part> {
    pub fn chunks(&'a self) -> impl Iterator<Item = Chunk<'a>> {
        chunk_views(&*self.inner.chunks, self.inner.content.content())
    }
}

pub(crate) struct ChunkedInner<'a, T, U> {
    pub(super) content: T,
    pub(super) chunks: U,
    pub(super) index: &'a HashMap<String, Range<usize>>,
}

impl<'a, T, U: Deref<Target = [ChunkData]>> ChunkedInner<'a, T, U> {
    fn part_range(&self, part: &Part) -> Range<usize> {
        self.index
            .get(part.id())
            .cloned()
            .expect("text part should have been chunked")
    }

    fn chunks_by_part<'b>(&'b self, part: &'b Part) -> impl Iterator<Item = Chunk<'b>> {
        chunk_views(&self.chunks[self.part_range(part)], part.content())
    }
}

fn chunk_views<'b>(chunks: &'b [ChunkData], source: &'b str) -> impl Iterator<Item = Chunk<'b>> {
    chunks.iter().map(move |data| Chunk { source, data })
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
) -> Result<ChunkedMut<'a, &'a Text>, ChunkerError> {
    let chunker_id = CompFingerprint::from(chunker);
    let cache = cache.chunks(chunker_id).await;
    cache.make_valid(text, chunker)?;
    let (chunks, index) = cache.chunks_and_index_mut();
    Ok(ChunkedMut {
        inner: ChunkedInner {
            content: text,
            chunks,
            index,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        chunking::test_chunker::FixedSizeChunkerExtension, embedding::Embedding,
        extension::TryIntoComp, library::document::cache::ChunkCache,
    };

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
        let (chunks, index) = cache.chunks_and_index();
        let inner = ChunkedInner {
            content: &text,
            chunks,
            index,
        };

        let [a, b] = text.parts() else { unreachable!() };
        assert_eq!(
            contents(inner.chunks_by_part(a)),
            vec!["hello", " worl", "d"]
        );
        assert_eq!(contents(inner.chunks_by_part(b)), vec!["xyz"]);
    }

    #[test]
    fn parts_mut_yields_each_part_with_its_own_chunks_in_text_order() {
        let text: Text = [Part::new("a", "hello world"), Part::new("b", "xyz")]
            .into_iter()
            .collect();
        let mut cache = validated_cache(&text, 5);
        let (chunks, index) = cache.chunks_and_index_mut();
        let mut view = ChunkedMut {
            inner: ChunkedInner {
                content: &text,
                chunks,
                index,
            },
        };

        let seen: Vec<(String, Vec<String>)> = view
            .parts_mut()
            .map(|part| (part.inner.content.id().to_string(), contents(part.chunks())))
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
        let text: Text = [Part::new("a", "hello world"), Part::new("b", "xyz")]
            .into_iter()
            .collect();
        let mut cache = validated_cache(&text, 5);
        {
            let (chunks, index) = cache.chunks_and_index_mut();
            let mut view = ChunkedMut {
                inner: ChunkedInner {
                    content: &text,
                    chunks,
                    index,
                },
            };
            for part in view.parts_mut() {
                if part.inner.content.id() == "b" {
                    part.inner.chunks[0]
                        .embeddings
                        .insert("m".into(), Embedding(vec![1.0]));
                }
            }
        }

        assert!(
            cache
                .part("a")
                .iter()
                .all(|c| !c.embeddings.contains_key("m"))
        );
        assert!(cache.part("b")[0].embeddings.contains_key("m"));
    }

    #[test]
    fn part_view_yields_only_that_parts_chunks() {
        let text: Text = [Part::new("a", "hello world"), Part::new("b", "xyz")]
            .into_iter()
            .collect();
        let cache = validated_cache(&text, 5);
        let (chunks, index) = cache.chunks_and_index();
        let view = Chunked {
            inner: ChunkedInner {
                content: &text,
                chunks,
                index,
            },
        };

        assert_eq!(contents(view.chunks()), vec!["hello", " worl", "d", "xyz"]);
        assert_eq!(
            contents(view.part("a").unwrap().chunks()),
            vec!["hello", " worl", "d"]
        );
        assert_eq!(contents(view.part("b").unwrap().chunks()), vec!["xyz"]);
        assert!(view.part("missing").is_none());
    }
}
