use sha2::{Digest, Sha256};
use std::sync::OnceLock;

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

    /// Reads a text. `doc_parts` is the metadata field, which gives the unit of the markers that
    /// divide the text into parts, see [`part_unit`].
    pub(crate) fn import(&mut self, source_str: Option<&str>, doc_parts: Option<&str>) {
        // Invalidate hash
        self.hash = OnceLock::new();

        match (source_str, part_unit(doc_parts)) {
            // Text only has one part
            (Some(text), None) => {
                self.parts = vec![PartData::new("", text)];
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
            [part]
                if part.id.is_empty() && part.marker.as_deref().unwrap_or_default().is_empty() =>
            {
                let text = part.content.clone() + part.end.unwrap_or_default();
                if current_unit.is_some_and(|unit| !is_undivided(&split_parts(&text, unit))) {
                    *doc_parts = None;
                }
                Some(text)
            }
            parts => {
                if let Some(unit) = current_unit {
                    let text = join_parts(parts, unit, true);
                    if is_same_division(&split_parts(&text, unit), parts) || !is_used(unit, parts) {
                        return Some(text);
                    }
                }
                let numbered = (2..).map(|n| format!("{DEFAULT_UNIT}-{n}"));
                let unit = std::iter::once(DEFAULT_UNIT.to_string())
                    .chain(numbered)
                    .find(|unit| !is_used(unit, parts))
                    .expect("the content uses a finite number of units");
                let text = join_parts(parts, &unit, false);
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

fn is_undivided(parts: &[PartData]) -> bool {
    matches!(parts, [part] if part.marker.is_none())
}

fn is_same_division(a: &[PartData], b: &[PartData]) -> bool {
    let content = |part: &PartData| (part.id.clone(), part.content.clone());
    a.iter().map(content).eq(b.iter().map(content))
}

/// Whether there are markers with this unit within the content of any part.
fn is_used(unit: &str, parts: &[PartData]) -> bool {
    parts.iter().any(|part| {
        let content = part.content.to_markdown(WITH_MILESTONES);
        content.regions().any(|region| &*region.unit == unit)
    })
}

/// Joins `parts` with markers of the given unit. If `keep_markers`, markers from the file are used as
/// they are. Otherwise, all are written anew, but blank lines before them are kept.
fn join_parts(parts: &[PartData], unit: &str, keep_markers: bool) -> String {
    let new_marker = |part: &PartData| {
        "".to_markdown(WITHOUT_XML)
            .prepend_milestone(unit, &part.id, vec![])
    };
    let mut text = String::new();
    for (idx, part) in parts.iter().enumerate() {
        match &part.marker {
            Some(marker) if keep_markers || marker.is_empty() => text.push_str(marker),
            Some(marker) => {
                text.push_str(&marker[..marker.find("<milestone").unwrap_or(0)]);
                text.push_str(&new_marker(part));
            }
            None => text.push_str(&new_marker(part)),
        }
        text.push_str(&part.content);
        // A new marker has to be on its own line
        let is_before_new = parts
            .get(idx + 1)
            .is_some_and(|next| next.marker.is_none() || !keep_markers);
        text.push_str(match part.end {
            Some("") if is_before_new => "\n",
            Some(end) => end,
            None => "\n",
        });
    }
    text
}

/// Splits `text` at the markers with the given unit. Exporting the parts gives the same text again.
///
/// Text before the first marker becomes a part with an empty ID. Markers whose ID is already used
/// are left in the text.
fn split_parts(text: &str, unit: &str) -> Vec<PartData> {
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
        return vec![PartData::new("", text)];
    }

    let mut parts = Vec::new();
    // Blank lines before the first marker are kept along with it
    let mut previous_end = 0;
    if has_intro {
        previous_end = markers[0].1;
        parts.push(PartData::imported("", "", &text[..previous_end]));
    }
    for (idx, (id, _, content_start)) in markers.iter().enumerate() {
        let end = markers
            .get(idx + 1)
            .map_or(text.len(), |(_, start, _)| *start);
        // `export` writes a newline after each marker
        let content = &text[*content_start..end];
        let newline = ["\r\n", "\n"].into_iter().find(|n| content.starts_with(n));
        let content_start = content_start + newline.map_or(0, str::len);
        parts.push(PartData::imported(
            id,
            &text[previous_end..content_start],
            &text[content_start..end],
        ));
        previous_end = end;
    }
    parts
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
    /// The marker as it is written in the file, along with the line break after it. Empty for text
    /// before the first marker. `None` if the part is new, so that there is no marker yet.
    marker: Option<String>,
    /// The line break after the content, or an empty string. `None` if the part is new.
    end: Option<&'static str>,
}

impl PartData {
    pub fn new(id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            content: content.into(),
            marker: None,
            end: None,
        }
    }

    /// `content` includes the line break at its end, if there is one.
    fn imported(id: &str, marker: &str, content: &str) -> Self {
        let line_break = ["\r\n", "\n"].into_iter().find(|n| content.ends_with(n));
        let end = line_break.unwrap_or_default();
        Self {
            id: id.to_string(),
            content: content[..content.len() - end.len()].to_string(),
            marker: Some(marker.to_string()),
            end: Some(end),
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

    fn import(text: &str) -> TextData {
        let mut data = TextData::new();
        data.import(Some(text), Some(""));
        data
    }

    fn parts(data: &TextData) -> Vec<(&str, &str)> {
        data.parts.iter().map(|p| (p.id(), p.content())).collect()
    }

    #[test]
    fn text_before_the_first_part_marker_is_a_part_without_id() {
        let data = import("intro\n<milestone unit=\"part\" n=\"1\" />\none\n");
        assert_eq!(parts(&data), [("", "intro"), ("1", "one")]);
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
        data.push_part("2", "two");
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
            let data: TextData = [PartData::new("1", "one"), PartData::new("2", content)]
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
                PartData::new("1", html),
                PartData::new("2", html),
                PartData::new("3", "text"),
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
            let data: TextData = [PartData::new("1", "one"), PartData::new(id, "two")]
                .into_iter()
                .collect();
            let text = data.export(&mut None).unwrap();
            assert_eq!(parts(&import(&text)), [("1", "one"), (id, "two")], "{text}");
        }
    }
}
