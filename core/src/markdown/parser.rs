//! A Markdown parser for text with XML tags.
//!
//! In Markdown, a line that consists of a tag starts an HTML block, which includes everything up to
//! the next blank line. We want tags such as milestones to stand on their own, so that the text after
//! them is parsed like any other. For this, the text is divided after such tags, and each segment is
//! parsed separately.

use std::{collections::HashMap, ops::Range, rc::Rc, vec};

use pulldown_cmark::{BrokenLink, BrokenLinkCallback, CowStr, Event, OffsetIter, Tag};

use super::{Markdown, Options, xml, xml::XmlTag};

/// An iterator over Markdown events and their positions. HTML blocks end after the first tag that
/// passes the filter in [`Options`], unless they are inside of another block, such as a list.
#[derive(Debug)]
pub(super) struct Parser<'a> {
    md: &'a Markdown<'a>,
    definitions: Rc<Definitions<'a>>,
    segments: vec::IntoIter<Range<usize>>,
    /// The parser of the current segment, and where that starts.
    current: Option<(usize, OffsetIter<'a, Lookup<'a>>)>,
}

impl<'a> Parser<'a> {
    pub fn new(md: &'a Markdown<'a>) -> Self {
        let segments = segments(md);
        let mut definitions = Definitions::default();
        if md.options.xml_filter.is_some() {
            // Otherwise, the whole text is parsed at once
            for segment in &segments {
                definitions.add(md, segment.clone());
            }
        }
        Self {
            md,
            definitions: Rc::new(definitions),
            segments: segments.into_iter(),
            current: None,
        }
    }

    /// Parses only `range` of the text, but link references can be defined anywhere.
    pub fn for_range(&self, range: Range<usize>) -> Self {
        Self {
            md: self.md,
            definitions: self.definitions.clone(),
            segments: vec![range].into_iter(),
            current: None,
        }
    }
}

impl<'a> Iterator for Parser<'a> {
    type Item = (Event<'a>, Range<usize>);

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some((start, parser)) = &mut self.current
                && let Some((event, range)) = parser.next()
            {
                return Some((event, *start + range.start..*start + range.end));
            }
            let segment = self.segments.next()?;
            let parser = parse(self.md, segment.clone(), Lookup(self.definitions.clone()));
            self.current = Some((segment.start, parser));
        }
    }
}

fn parse<'a, F: BrokenLinkCallback<'a>>(
    md: &Markdown<'a>,
    range: Range<usize>,
    lookup: F,
) -> OffsetIter<'a, F> {
    let mut options = md.options.md_options;
    if range.start > 0 {
        // Metadata can only be at the start of the text
        options.remove(pulldown_cmark::Options::ENABLE_YAML_STYLE_METADATA_BLOCKS);
    }
    let text = &md.content[range];
    pulldown_cmark::Parser::new_with_broken_link_callback(text, options, Some(lookup))
        .into_offset_iter()
}

/// Divides the text after each tag that would otherwise make the text after it part of an HTML block.
fn segments(md: &Markdown<'_>) -> Vec<Range<usize>> {
    let mut segments = Vec::new();
    let mut start = 0;
    if md.options.xml_filter.is_some() {
        while let Some(end) = end_of_segment(md, start) {
            segments.push(start..end);
            start = end;
        }
    }
    segments.push(start..md.content.len());
    segments
}

/// Finds the end of the first tag in an HTML block after `start`.
fn end_of_segment(md: &Markdown<'_>, start: usize) -> Option<usize> {
    // The parser always reads all of the text it is given. Blocks do not depend on what follows them,
    // so start with a small part.
    let mut len = 4096;
    loop {
        let rest = md.content.as_bytes().get(start + len..).unwrap_or_default();
        let line_break = rest.iter().position(|&byte| byte == b'\n');
        let end = line_break.map_or(md.content.len(), |pos| start + len + pos + 1);
        let is_complete = end == md.content.len();
        let tag = html_blocks(md, start..end)
            // The last block may continue
            .filter(|block| is_complete || block.end < end)
            .find_map(|block| find_tag(md.content, block, &md.options));
        if let Some((tag, _)) = tag {
            return Some(tag.end);
        }
        if is_complete {
            return None;
        }
        len *= 2;
    }
}

/// The HTML blocks in `range` that are not inside of another block.
fn html_blocks<'a>(
    md: &Markdown<'a>,
    range: Range<usize>,
) -> impl Iterator<Item = Range<usize>> + use<'a> {
    let mut depth = 0;
    parse(md, range.clone(), NoLookup).filter_map(move |(event, block)| {
        match event {
            Event::Start(tag) => {
                depth += 1;
                let is_html = depth == 1 && matches!(tag, Tag::HtmlBlock);
                return is_html.then_some(range.start + block.start..range.start + block.end);
            }
            Event::End(_) => depth -= 1,
            _ => {}
        }
        None
    })
}

/// Finds the first tag in `range` that passes the filter in `options`.
pub(super) fn find_tag<'a>(
    content: &'a str,
    range: Range<usize>,
    options: &Options<'_>,
) -> Option<(Range<usize>, XmlTag<'a>)> {
    let filter = options.xml_filter?;
    let mut start = range.start;
    while let Some((tag_range, tag)) = xml::parse_tag(&content[start..range.end]) {
        if filter(&tag) {
            return Some((start + tag_range.start..start + tag_range.end, tag));
        }
        start += tag_range.end;
    }
    None
}

/// The targets and titles of link references, by their normalized label.
#[derive(Debug, Default)]
struct Definitions<'a>(HashMap<String, (CowStr<'a>, CowStr<'a>)>);

impl<'a> Definitions<'a> {
    fn add(&mut self, md: &Markdown<'a>, range: Range<usize>) {
        let parser = parse(md, range, NoLookup);
        for (label, definition) in parser.reference_definitions().iter() {
            // Keep the reference to the text, which shows where the target is
            let target = match md.position_of(&definition.dest) {
                Some(range) => CowStr::Borrowed(&md.content[range]),
                None => definition.dest.clone().into_static(),
            };
            let title = definition.title.clone().unwrap_or("".into()).into_static();
            // The first one counts
            let label = normalize_label(label);
            self.0.entry(label).or_insert((target, title));
        }
    }
}

fn normalize_label(label: &str) -> String {
    let words: Vec<_> = label.split_whitespace().collect();
    words.join(" ").to_lowercase()
}

/// Looks up references that are not defined in the same segment.
#[derive(Debug)]
struct Lookup<'a>(Rc<Definitions<'a>>);

impl<'a> BrokenLinkCallback<'a> for Lookup<'a> {
    fn handle_broken_link(&mut self, link: BrokenLink<'a>) -> Option<(CowStr<'a>, CowStr<'a>)> {
        let Definitions(definitions) = &*self.0;
        definitions.get(&normalize_label(&link.reference)).cloned()
    }
}

struct NoLookup;

impl<'a> BrokenLinkCallback<'a> for NoLookup {
    fn handle_broken_link(&mut self, _: BrokenLink<'a>) -> Option<(CowStr<'a>, CowStr<'a>)> {
        None
    }
}
