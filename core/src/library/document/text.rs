use sha2::{Digest, Sha256};
use std::{collections::HashSet, sync::OnceLock};

use tracing::warn;

use crate::{
    chunking::{Chunker, ChunkerError},
    extension::Comp,
    library::HashValue,
    markdown::{ToMarkdown, WITH_MILESTONES, WITHOUT_XML},
};

use super::cache::{self, ChunkData};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct TextData {
    hash: OnceLock<HashValue>,
    parts: Vec<PartBuf>,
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
                    hasher.update(part.id().unwrap_or_default().as_bytes());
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

    pub(crate) fn part_data(&self) -> &[PartBuf] {
        &self.parts
    }

    pub fn parts_mut(&mut self) -> &mut [PartBuf] {
        // Text may change, so invalidate the hash
        self.hash = OnceLock::new();
        &mut self.parts
    }

    pub(super) fn set_text(&mut self, text: String) {
        self.hash = OnceLock::new();
        self.parts = match text.is_empty() {
            true => Vec::new(),
            false => vec![PartBuf::unnamed(text)],
        };
    }

    fn set_parts(&mut self, mut parts: Vec<PartBuf>) -> Result<(), SetPartsError> {
        let mut ids = HashSet::new();
        for (idx, part) in parts.iter().enumerate() {
            match part.id() {
                None if idx > 0 => return Err(SetPartsError::UnnamedPart),
                None => {}
                Some("") => return Err(SetPartsError::EmptyId),
                Some(id) if !ids.insert(id) => {
                    return Err(SetPartsError::DuplicateId(id.to_string()));
                }
                Some(_) => {}
            }
        }
        // Blank text before the first marker is not a part
        if let [first, _, ..] = &parts[..]
            && first.id.is_none()
            && first.content.trim().is_empty()
        {
            parts.remove(0);
        }
        // A part can only end without a line break if it is still followed by the same marker
        let follows = |a: &PartBuf, b: &PartBuf| {
            let mut pairs = self.parts.windows(2);
            pairs.any(|pair| pair[0].id == a.id && pair[1].id == b.id)
        };
        for idx in 1..parts.len() {
            if parts[idx - 1].end == Some("") && !follows(&parts[idx - 1], &parts[idx]) {
                parts[idx - 1].end = None;
            }
        }
        if !is_undivided(&parts) {
            let unit = unused_unit(&parts);
            let divided = split_parts(&join_parts(&parts, &unit), &unit);
            let content = |part: &PartBuf| (part.id.clone(), part.content.clone());
            let mut divided = divided.iter().map(content);
            if let Some(part) = parts.iter().find(|p| divided.next() != Some(content(p))) {
                return Err(SetPartsError::Inseparable(
                    part.id.clone().unwrap_or_default(),
                ));
            }
        }
        self.hash = OnceLock::new();
        self.parts = parts;
        Ok(())
    }

    /// Reads a text. `doc_parts` is the metadata field, which gives the unit of the markers that
    /// divide the text into parts, see [`part_unit`].
    pub(crate) fn import(&mut self, source_str: Option<&str>, doc_parts: Option<&str>) {
        // Invalidate hash
        self.hash = OnceLock::new();

        match (source_str, part_unit(doc_parts)) {
            // Text only has one part
            (Some(text), None) => {
                self.parts = vec![PartBuf::unnamed(text)];
            }
            // Text has multiple parts divided by XML milestones
            (Some(text), Some(unit)) => {
                self.parts = split_parts(text, unit);
            }
            // No text
            (None, _) => {
                self.parts.clear();
            }
        }
    }

    /// Writes the text, so that importing it with the resulting value of `doc_parts` gives the same
    /// parts. This should be the current metadata field, which is only changed if necessary.
    pub(crate) fn export(&self, doc_parts: &mut Option<String>) -> Option<String> {
        let current_unit = part_unit(doc_parts.as_deref());
        match &self.parts[..] {
            [] => None,
            parts if is_undivided(parts) => {
                let text = join_parts(parts, DEFAULT_UNIT);
                if current_unit.is_some_and(|unit| !is_undivided(&split_parts(&text, unit))) {
                    *doc_parts = None;
                }
                Some(text)
            }
            parts => {
                if let Some(unit) = current_unit {
                    let text = join_parts(parts, unit);
                    if is_same_division(&split_parts(&text, unit), parts) || !is_used(unit, parts) {
                        return Some(text);
                    }
                }
                let unit = unused_unit(parts);
                let text = join_parts(parts, &unit);
                *doc_parts = Some(unit);
                Some(text)
            }
        }
    }
}

const DEFAULT_UNIT: &str = "part";

/// The unit of the markers that divide a text into parts, according to the metadata field
/// `doc_parts`. `None` if the text is not divided.
pub(super) fn part_unit(doc_parts: Option<&str>) -> Option<&str> {
    // Earlier versions left the field empty
    doc_parts.map(|unit| if unit.is_empty() { DEFAULT_UNIT } else { unit })
}

fn is_undivided(parts: &[PartBuf]) -> bool {
    matches!(parts, [part] if part.id.is_none() && part.marker.is_none())
}

fn is_same_division(a: &[PartBuf], b: &[PartBuf]) -> bool {
    let content = |part: &PartBuf| (part.id.clone(), part.content.clone());
    a.iter().map(content).eq(b.iter().map(content))
}

/// Whether there are markers with this unit within the content of any part.
fn is_used(unit: &str, parts: &[PartBuf]) -> bool {
    parts.iter().any(|part| {
        let content = part.content.to_markdown(WITH_MILESTONES);
        content.regions().any(|region| &*region.unit == unit)
    })
}

/// A unit for the markers between `parts` that their content does not use.
fn unused_unit(parts: &[PartBuf]) -> String {
    let numbered = (2..).map(|n| format!("{DEFAULT_UNIT}-{n}"));
    std::iter::once(DEFAULT_UNIT.to_string())
        .chain(numbered)
        .find(|unit| !is_used(unit, parts))
        .expect("the content uses a finite number of units")
}

/// Joins `parts` with markers of the given unit. Markers from a file are used as they are, unless
/// they have another unit.
fn join_parts(parts: &[PartBuf], unit: &str) -> String {
    let mut text = String::new();
    let mut previous_end = "";
    for (idx, part) in parts.iter().enumerate() {
        match &part.marker {
            Some(marker) if marker.unit == unit => {
                text.push_str(previous_end);
                text.push_str(&marker.text);
            }
            // The first part does not need a marker
            None if part.id.is_none() => {}
            marker => {
                // A new marker has to be on its own line
                text.push_str(match previous_end {
                    "" if idx > 0 => "\n",
                    end => end,
                });
                // Keep blank lines before it
                if let Some(marker) = marker {
                    let start = marker.text.find("<milestone").unwrap_or_default();
                    text.push_str(&marker.text[..start]);
                }
                let id = part.id().unwrap_or_default();
                let marker = "".to_markdown(WITHOUT_XML);
                text.push_str(&marker.prepend_milestone(unit, id, vec![]));
            }
        }
        text.push_str(&part.content);
        previous_end = match part.end {
            Some(end) => end,
            None if is_undivided(parts) => "",
            None => "\n",
        };
    }
    text.push_str(previous_end);
    text
}

/// Replaces the markers that divide `text` into parts with spaces, so that everything else keeps its
/// position. `doc_parts` is the metadata field.
///
/// Markdown parsers would otherwise take text directly after a marker for HTML.
pub(super) fn blank_markers(text: &str, doc_parts: Option<&str>) -> String {
    let mut blanked = text.to_string();
    let Some(unit) = part_unit(doc_parts) else {
        return blanked;
    };
    for region in text.to_markdown(WITH_MILESTONES).regions() {
        let end = region.range.start;
        if &*region.unit == unit
            && let Some(start) = text[..end].rfind("<milestone")
        {
            blanked.replace_range(start..end, &" ".repeat(end - start));
        }
    }
    blanked
}

/// Splits `text` at the markers with the given unit. Exporting the parts gives the same text again.
///
/// Text before the first marker becomes a part without an ID. Markers whose ID is already used are
/// left in the text.
fn split_parts(text: &str, unit: &str) -> Vec<PartBuf> {
    // The IDs, with the positions of the markers and of the text after them
    let mut markers: Vec<(String, usize, usize)> = Vec::new();
    let mut has_intro = false;
    for region in text.to_markdown(WITH_MILESTONES).regions() {
        if &*region.unit != unit {
            continue;
        }
        let content_start = region.range.start;
        let marker_start = text[..content_start].rfind("<milestone");
        let marker_start = marker_start.unwrap_or(content_start);
        if markers.is_empty() {
            has_intro = !text[..marker_start].trim().is_empty();
        }
        let id = region.value.to_string();
        if markers.iter().any(|(other, ..)| *other == id) || (has_intro && id.is_empty()) {
            warn!("Ignoring marker with duplicate text part id '{}'", id);
            continue;
        }
        markers.push((id, marker_start, content_start));
    }
    if markers.is_empty() {
        return vec![PartBuf::unnamed(text)];
    }

    let mut parts = Vec::new();
    // Blank lines before the first marker are kept along with it
    let mut previous_end = 0;
    if has_intro {
        previous_end = markers[0].1;
        parts.push(PartBuf::imported("", None, &text[..previous_end]));
    }
    for (idx, (id, _, content_start)) in markers.iter().enumerate() {
        let end = markers
            .get(idx + 1)
            .map_or(text.len(), |(_, start, _)| *start);
        // `export` writes a newline after each marker
        let content = &text[*content_start..end];
        let newline = ["\r\n", "\n"].into_iter().find(|n| content.starts_with(n));
        let content_start = content_start + newline.map_or(0, str::len);
        parts.push(PartBuf::imported(
            id,
            Some(Marker {
                unit: unit.to_string(),
                text: text[previous_end..content_start].to_string(),
            }),
            &text[content_start..end],
        ));
        previous_end = end;
    }
    parts
}

impl FromIterator<PartBuf> for TextData {
    fn from_iter<T: IntoIterator<Item = PartBuf>>(iter: T) -> Self {
        let mut text = TextData::new();
        text.parts = iter.into_iter().collect();
        text
    }
}

/// Errors of [`TextMut::set_parts`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SetPartsError {
    #[error("There are several text parts with the ID {0:?}")]
    DuplicateId(String),

    #[error("The ID of a text part is empty")]
    EmptyId,

    #[error("Only the first text part can be without an ID")]
    UnnamedPart,

    #[error("The end of text part {0:?} would not be recognized because of its content")]
    Inseparable(String),
}

/// An owned part of a text. See [`TextMut::to_parts`] and [`TextMut::set_parts`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PartBuf {
    id: Option<String>,
    content: String,
    /// The marker in the file, if there is one.
    marker: Option<Marker>,
    /// The line break after the content, or an empty string. `None` if the part is new.
    end: Option<&'static str>,
}

/// A marker as it is written in a file.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Marker {
    unit: String,
    /// Includes the line break after the marker, and any blank lines before the first one.
    text: String,
}

impl PartBuf {
    pub fn new(id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            id: Some(id.into()),
            ..Self::unnamed(content)
        }
    }

    fn unnamed(content: impl Into<String>) -> Self {
        Self {
            id: None,
            content: content.into(),
            marker: None,
            end: None,
        }
    }

    /// `content` includes the line break at its end, if there is one.
    fn imported(id: &str, marker: Option<Marker>, content: &str) -> Self {
        let line_break = ["\r\n", "\n"].into_iter().find(|n| content.ends_with(n));
        let end = line_break.unwrap_or_default();
        Self {
            id: Some(id.to_string()).filter(|id| !id.is_empty()),
            content: content[..content.len() - end.len()].to_string(),
            marker,
            end: Some(end),
        }
    }

    /// `None` if the text is not divided into parts, or if this is the text before the first marker.
    pub fn id(&self) -> Option<&str> {
        self.id.as_deref()
    }

    pub fn set_id(&mut self, id: impl Into<String>) {
        self.id = Some(id.into());
        // It has the old ID
        self.marker = None;
    }

    pub fn content(&self) -> &str {
        &self.content
    }

    pub fn content_mut(&mut self) -> &mut String {
        &mut self.content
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

    pub(crate) fn export(&self, doc_parts: &mut Option<String>) -> Option<String> {
        self.data.export(doc_parts)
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

    pub fn part<'i>(&self, id: impl Into<Option<&'i str>>) -> Option<Part<'_, &[ChunkData]>> {
        let id = id.into();
        self.parts().find(|part| part.id() == id)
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

    pub fn part<'i>(&self, id: impl Into<Option<&'i str>>) -> Option<Part<'_, &[ChunkData]>> {
        let id = id.into();
        self.parts().find(|part| part.id() == id)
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
                .get(part.id().unwrap_or_default())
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
    data: &'a PartBuf,
    chunks: C,
}

impl<'a, C> Part<'a, C> {
    pub fn id(&self) -> Option<&'a str> {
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

    /// Replaces the whole text with one that is not divided into parts.
    pub fn set_text(&mut self, text: impl Into<String>) {
        self.data.set_text(text.into());
    }

    /// Replaces the whole text with the given parts. To rearrange or delete parts, or to add some,
    /// start with [`Self::to_parts`].
    ///
    /// # Errors
    ///
    /// Each part needs a unique ID. Only the first one can be without, if it was so before. In case of
    /// an error, the text stays as it is.
    pub fn set_parts(
        &mut self,
        parts: impl IntoIterator<Item = PartBuf>,
    ) -> Result<(), SetPartsError> {
        self.data.set_parts(parts.into_iter().collect())
    }

    /// Returns a copy of all parts. A text that is not divided has one part without an ID, or none if
    /// it is empty.
    pub fn to_parts(&self) -> Vec<PartBuf> {
        self.data.parts.clone()
    }

    pub fn part_mut(&mut self, id: &str) -> Option<PartMut<'_>> {
        self.parts_mut().find(|part| part.id() == Some(id))
    }

    pub fn parts_mut(&mut self) -> impl ExactSizeIterator<Item = PartMut<'_>> {
        // Parts may be mutated through the returned views, so invalidate the hash
        self.data.hash = OnceLock::new();
        self.data.parts.iter_mut().map(|data| PartMut { data })
    }
}

#[derive(Debug)]
pub struct PartMut<'a> {
    data: &'a mut PartBuf,
}

impl PartMut<'_> {
    pub fn id(&self) -> Option<&str> {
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
        &self.source[self.data.range().clone()]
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
        [PartBuf::new("a", "hello world"), PartBuf::new("b", "xyz")]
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
            .map(|part| (part.id().unwrap().to_string(), contents(part.chunks())))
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
                if part.id() == Some("b") {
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
                if part.id() == Some("a") {
                    part.content_mut().push_str("!");
                }
            }
        }

        assert_ne!(text.hash(), before);
        assert_eq!(text.part_data()[0].id(), Some("a"));
        assert_eq!(text.part_data()[0].content(), "hello world!");
        assert_eq!(text.part_data()[1].content(), "xyz");
    }

    fn import(text: &str) -> TextData {
        let mut data = TextData::new();
        data.import(Some(text), Some(""));
        data
    }

    fn parts(data: &TextData) -> Vec<(&str, &str)> {
        let parts = data.parts.iter();
        parts
            .map(|p| (p.id().unwrap_or("-"), p.content()))
            .collect()
    }

    #[test]
    fn text_before_the_first_part_marker_is_a_part_without_id() {
        let data = import("intro\n<milestone unit=\"part\" n=\"1\" />\none\n");
        assert_eq!(parts(&data), [("-", "intro"), ("1", "one")]);
    }

    #[test]
    fn marker_with_duplicate_id_stays_in_the_text() {
        let data = import(
            "<milestone unit=\"part\" n=\"1\" />\none\n<milestone unit=\"part\" n=\"1\" />\nmore\n",
        );
        assert_eq!(
            parts(&data),
            [("1", "one\n<milestone unit=\"part\" n=\"1\" />\nmore")]
        );
    }

    #[test]
    fn importing_and_exporting_changes_nothing() {
        for text in [
            "no markers\n",
            "",
            "<milestone unit=\"part\" n=\"1\" />\none\n<milestone unit=\"part\" n=\"2\" />\ntwo\n",
            // Text before the first marker
            "intro\n\n<milestone unit=\"part\" n=\"1\" />\none\n",
            "\n\n<milestone unit=\"part\" n=\"1\" />\none\n",
            // Other ways to write markers
            "<milestone n='1' unit='part'/>\n\none\n\n\n<milestone unit=\"part\" n=\"2\" x=\"y\"/>\ntwo",
            "one <milestone unit=\"part\" n=\"1\"/> two",
            "<milestone unit=\"part\" n=\"\" />\none\n",
            // Windows line endings
            "intro\r\n<milestone unit=\"part\" n=\"1\" />\r\none\r\n",
            // Duplicate IDs
            "<milestone unit=\"part\" n=\"1\" />\na\n<milestone unit=\"part\" n=\"1\" />\nb\n<milestone unit=\"part\" n=\"2\" />\nc\n",
            "a\n<milestone unit=\"part\" n=\"\" />\nb\n",
            // Another unit
            "<milestone unit=\"part\" n=\"1\" />\n<milestone unit=\"page\" n=\"1\" />\na\n<milestone unit=\"page\" n=\"2\" />\nb\n",
        ] {
            let mut unit = Some(String::new());
            assert_eq!(import(text).export(&mut unit).as_deref(), Some(text));
            assert_eq!(unit.as_deref(), Some(""));
        }
    }

    #[test]
    fn windows_line_endings_around_markers_are_not_part_of_the_content() {
        let data = import("<milestone unit=\"part\" n=\"1\" />\r\none\r\n");
        assert_eq!(parts(&data), [("1", "one")]);
    }

    #[test]
    fn part_added_after_text_without_final_newline_can_be_imported() {
        let mut data = import("<milestone unit=\"part\" n=\"1\" />\none");
        data.parts.push(PartBuf::new("2", "two"));
        let text = data.export(&mut None).unwrap();
        assert_eq!(parts(&import(&text)), [("1", "one"), ("2", "two")]);
    }

    fn import_with_unit(text: &str, unit: &str) -> TextData {
        let mut data = TextData::new();
        data.import(Some(text), Some(unit));
        data
    }

    #[test]
    fn text_is_divided_by_the_given_unit() {
        let text = "<milestone unit=\"page\" n=\"1\" />\none <milestone unit=\"part\" n=\"x\" />\n<milestone unit=\"page\" n=\"2\" />\ntwo\n";
        let data = import_with_unit(text, "page");
        assert_eq!(
            parts(&data),
            [
                ("1", "one <milestone unit=\"part\" n=\"x\" />"),
                ("2", "two")
            ]
        );
        let mut unit = Some("page".to_string());
        assert_eq!(data.export(&mut unit).as_deref(), Some(text));
        assert_eq!(unit.as_deref(), Some("page"));
    }

    #[test]
    fn unit_is_part_unless_the_content_uses_it() {
        const MARKER: &str = "<milestone unit=\"part\" n=\"9\" />";
        for (content, expected) in [("two", "part"), (MARKER, "part-2")] {
            let data: TextData = [PartBuf::new("1", "one"), PartBuf::new("2", content)]
                .into_iter()
                .collect();
            let mut unit = None;
            let text = data.export(&mut unit).unwrap();
            assert_eq!(unit.as_deref(), Some(expected));
            assert_eq!(
                parts(&import_with_unit(&text, expected)),
                [("1", "one"), ("2", content)]
            );
        }
    }

    #[test]
    fn unit_changes_if_new_content_uses_it() {
        const MARKER: &str = "<milestone unit=\"part\" n=\"9\" />";
        let mut data = import("intro\n\n<milestone unit=\"part\" n=\"1\"/>\none\n");
        *data.parts_mut()[1].content_mut() = MARKER.to_string();
        let mut unit = Some(String::new());
        let text = data.export(&mut unit).unwrap();
        assert_eq!(unit.as_deref(), Some("part-2"));
        assert_eq!(
            text,
            format!("intro\n\n<milestone unit=\"part-2\" n=\"1\" />\n{MARKER}\n")
        );
    }

    #[test]
    fn parts_can_contain_html() {
        for html in ["<table><tr><td>1</td></tr></table>", "a <b>c</b>", "<div>"] {
            let data: TextData = [
                PartBuf::new("1", html),
                PartBuf::new("2", html),
                PartBuf::new("3", "text"),
            ]
            .into_iter()
            .collect();
            let text = data.export(&mut None).unwrap();
            assert_eq!(
                parts(&import(&text)),
                [("1", html), ("2", html), ("3", "text")]
            );
        }
    }

    #[test]
    fn undivided_text_with_markers_stays_undivided() {
        let mut data = import("text");
        *data.parts_mut()[0].content_mut() = "<milestone unit=\"part\" n=\"1\" />".to_string();
        let mut unit = Some(String::new());
        data.export(&mut unit);
        assert_eq!(unit, None);
    }

    #[test]
    fn part_ids_can_contain_any_characters() {
        for id in [
            "Costs \"2024\" & <more>",
            "it's",
            "&quot;",
            "two\n\nlines",
            "ü",
        ] {
            let data: TextData = [PartBuf::new("1", "one"), PartBuf::new(id, "two")]
                .into_iter()
                .collect();
            let text = data.export(&mut None).unwrap();
            assert_eq!(parts(&import(&text)), [("1", "one"), (id, "two")], "{text}");
        }
    }

    fn set_parts(text: &str, parts: Vec<PartBuf>) -> Result<TextData, SetPartsError> {
        let mut data = import(text);
        data.view_mut().set_parts(parts)?;
        Ok(data)
    }

    const THREE_PARTS: &str = "<milestone unit=\"part\" n=\"1\"/>\none\n<milestone unit=\"part\" n=\"2\" x=\"y\"/>\ntwo\n<milestone unit=\"part\" n=\"3\"/>\nthree";

    #[test]
    fn parts_can_be_rearranged_and_deleted() {
        let mut data = import(THREE_PARTS);
        let mut parts = data.view_mut().to_parts();
        parts.remove(0);
        parts.reverse();
        data.view_mut().set_parts(parts).unwrap();
        // The markers stay as they were
        assert_eq!(
            data.export(&mut Some(String::new())).unwrap(),
            "<milestone unit=\"part\" n=\"3\"/>\nthree\n<milestone unit=\"part\" n=\"2\" x=\"y\"/>\ntwo\n"
        );
    }

    #[test]
    fn part_can_get_a_new_id() {
        let mut data = import(THREE_PARTS);
        let mut parts = data.view_mut().to_parts();
        parts[1].set_id("new");
        data.view_mut().set_parts(parts).unwrap();
        let text = data.export(&mut None).unwrap();
        assert_eq!(
            self::parts(&import(&text)),
            [("1", "one"), ("new", "two"), ("3", "three")]
        );
    }

    #[test]
    fn parts_can_be_added_to_undivided_text() {
        let mut data = import("text");
        let mut parts = data.view_mut().to_parts();
        parts.push(PartBuf::new("1", "one"));
        data.view_mut().set_parts(parts).unwrap();
        assert_eq!(
            data.export(&mut None).unwrap(),
            "text\n<milestone unit=\"part\" n=\"1\" />\none\n"
        );
    }

    #[test]
    fn parts_from_text_with_another_unit_can_be_used() {
        let page = "<milestone unit=\"page\" n=\"9\"/>\nnine\n";
        let mut other = import_with_unit(page, "page");
        let mut parts = import(THREE_PARTS).view_mut().to_parts();
        parts.extend(other.view_mut().to_parts());
        let data = set_parts(THREE_PARTS, parts).unwrap();
        let mut unit = Some("part".to_string());
        let text = data.export(&mut unit).unwrap();
        assert_eq!(
            self::parts(&import_with_unit(&text, &unit.unwrap())),
            [("1", "one"), ("2", "two"), ("3", "three"), ("9", "nine")]
        );
    }

    #[test]
    fn invalid_parts_are_refused_and_change_nothing() {
        let unnamed = import("intro").view_mut().to_parts().remove(0);
        let new = |id: &str| PartBuf::new(id, "new");
        for (parts, expected) in [
            (
                vec![new("a"), new("a")],
                SetPartsError::DuplicateId("a".into()),
            ),
            (vec![new("a"), new("")], SetPartsError::EmptyId),
            (vec![new("a"), unnamed], SetPartsError::UnnamedPart),
            // The comment only ends in the next part
            (
                vec![PartBuf::new("a", "<!-- open"), PartBuf::new("b", "-->")],
                SetPartsError::Inseparable("a".into()),
            ),
        ] {
            let mut data = import(THREE_PARTS);
            assert_eq!(data.view_mut().set_parts(parts), Err(expected));
            assert_eq!(data, import(THREE_PARTS));
        }
    }

    #[test]
    fn unclosed_tags_do_not_hide_the_next_marker() {
        for content in [
            "<!-- open",
            "a <!b",
            "a <? b",
            "<![CDATA[ a",
            "<div",
            "```\ncode",
        ] {
            let parts = vec![PartBuf::new("1", content), PartBuf::new("2", "two")];
            let data = set_parts("", parts).expect(content);
            let text = data.export(&mut None).unwrap();
            assert_eq!(self::parts(&import(&text)), [("1", content), ("2", "two")]);
        }
    }

    #[test]
    fn set_text_replaces_all_parts() {
        let mut data = import(THREE_PARTS);
        data.view_mut().set_text("new");
        let mut unit = Some(String::new());
        assert_eq!(data.export(&mut unit).as_deref(), Some("new"));
    }

    #[test]
    fn part_mut_finds_part_by_id() {
        let mut data = import(THREE_PARTS);
        let mut text = data.view_mut();
        text.part_mut("2").unwrap().content_mut().push('!');
        assert!(text.part_mut("missing").is_none());
        assert_eq!(parts(&data)[1], ("2", "two!"));
    }
}
