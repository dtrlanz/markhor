use crate::{chunking::Chunker, extension::Id};

/// Index type for storing chunks in a vector store.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ChunkIdx {
    // TODO: make this more efficient by using numeric IDs for chunkers and text parts instead of strings
    pub(crate) chunker_id: Id<dyn Chunker>,
    pub(crate) text_part_id: Option<String>,
    pub(crate) chunk_idx: usize,
}

impl ChunkIdx {
    pub(crate) fn new(
        chunker_id: Id<dyn Chunker>,
        text_part_id: Option<&str>,
        chunk_idx: usize,
    ) -> Self {
        Self {
            chunker_id,
            text_part_id: text_part_id.map(str::to_string),
            chunk_idx,
        }
    }
}
