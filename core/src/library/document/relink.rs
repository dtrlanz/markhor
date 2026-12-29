//! Keeping links intact when a document is moved.
//!
//! The aim is that every link leads to the same file after the move as before. This concerns links to
//! the moved files, relative links in the moved document, and wiki links whose meaning changes because
//! a name becomes ambiguous or is no longer so.

use std::{
    cmp::Reverse,
    collections::{HashMap, HashSet},
    ops::Range,
    path::{Component, Path, PathBuf},
};

use serde_yaml_ng::Value;
use tokio::fs;
use tracing::{error, warn};

use super::{
    Document, MovePlan, front_matter,
    links::{join, resolve, split_suffix, with_md},
    replace_file,
    text::blank_markers,
};
use crate::{
    library::{AccessLibraryError, COLLECTION_CONFIG_DIR, HashValue},
    markdown::{Link, ToMarkdown, WITH_MILESTONES},
};

/// What moving a document does to the links in its collection. Documents are given by their path
/// within the collection after the move.
#[derive(Debug, Default)]
pub struct LinkChanges {
    /// Links that have to be updated, in the order of their documents.
    pub updates: Vec<LinkUpdate>,
    /// Links that have to be updated, but only by hand.
    pub manual: Vec<ManualLink>,
    /// Documents that could not be searched.
    pub unreadable: Vec<PathBuf>,

    /// Changes to the text of other documents.
    edits: Vec<FileEdits>,
    /// Changes to the text of the moved document.
    own_edits: Option<FileEdits>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkUpdate {
    pub source: PathBuf,
    pub old_target: String,
    pub new_target: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManualLink {
    pub source: PathBuf,
    pub target: String,
    pub reason: ManualLinkReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManualLinkReason {
    /// It was not clear which of several files the wiki link meant.
    Ambiguous,
    /// The link is in the metadata, which is not updated.
    InMetadata,
    /// The link has escaped characters, or the new target cannot be written as such a link.
    Unsupported,
}

/// Changes to a file. They are made directly in the file instead of saving the document, so that
/// everything else is certain to stay as it is.
#[derive(Debug)]
pub(super) struct FileEdits {
    /// The document, as a path within the collection after the move.
    source: PathBuf,
    /// Absolute path of the file. For the moved document, this is the path before the move.
    pub path: PathBuf,
    /// The content that the edits are based on.
    content: String,
    /// What to replace, without overlaps.
    replacements: Vec<(Range<usize>, String)>,
}

impl FileEdits {
    /// If this fails, the file stays as it is.
    async fn apply(&self) -> Result<(), AccessLibraryError> {
        replace_file(&self.path, &self.new_content().await?).await?;
        Ok(())
    }

    /// Fails if the file has changed since the edits were prepared.
    pub async fn new_content(&self) -> Result<String, AccessLibraryError> {
        if fs::read_to_string(&self.path).await? != self.content {
            return Err(AccessLibraryError::TextConflict(self.path.clone()));
        }
        let mut content = self.content.clone();
        // From back to front, so that the other ranges stay valid
        let mut replacements: Vec<_> = self.replacements.iter().collect();
        replacements.sort_by_key(|(range, _)| Reverse(range.start));
        for (range, new) in replacements {
            content.replace_range(range.clone(), new);
        }
        Ok(content)
    }

    /// Adds the new name of the attachments directory to the metadata.
    pub fn with_attachments(mut self, dir: &str) -> Result<Self, AccessLibraryError> {
        let block = front_matter::split(&self.content).0;
        let field = ("attachments".into(), Some(dir.into()));
        let new_block = front_matter::update(block, &[field]).ok_or_else(|| {
            AccessLibraryError::InvalidMetadata {
                path: self.path.clone(),
                reason: "cannot change front matter that is not a mapping".into(),
            }
        })?;
        self.replacements.push((0..block.len(), new_block));
        Ok(self)
    }
}

impl LinkChanges {
    /// Changes the text of other documents. Returns those for which this failed.
    pub(super) async fn apply_edits(&mut self) -> Vec<(PathBuf, AccessLibraryError)> {
        let mut failed = Vec::new();
        for edits in self.edits.drain(..) {
            if let Err(e) = edits.apply().await {
                failed.push((edits.source, e));
            }
        }
        failed
    }
}

impl Document {
    /// Finds out what [`Self::move_to`] with the same `path` would do to the links in the collection.
    /// This changes nothing.
    ///
    /// Only Markdown text and metadata are searched. Like [`Self::backlinks`], this reads all
    /// documents of the collection without checking which permissions they require.
    ///
    /// # Errors
    ///
    /// Returns an error if the document cannot be moved to `path`.
    pub async fn link_changes(
        &self,
        path: impl AsRef<Path>,
    ) -> Result<LinkChanges, AccessLibraryError> {
        let plan = self.plan_move(path.as_ref(), false).await?;
        self.link_changes_of(&plan).await
    }

    /// Moves the document like [`Self::move_to`], and updates links so that they lead to the same
    /// files as before. Only their targets are changed.
    ///
    /// The attachments directory is renamed along with the document if it was named after it, and if
    /// nothing else needs the old name.
    ///
    /// Also returns the documents whose links could not be updated.
    ///
    /// # Errors
    ///
    /// Returns an error if the document was not moved. In that case, no links are changed either. This
    /// happens if the document has unsaved changes and its file has to be updated.
    pub async fn move_and_update_links(
        &mut self,
        path: impl AsRef<Path>,
    ) -> Result<(LinkChanges, Vec<(PathBuf, AccessLibraryError)>), AccessLibraryError> {
        let mut plan = self.plan_move(path.as_ref(), true).await?;
        let mut changes = self.link_changes_of(&plan).await?;
        if let Some(new_dir) = &plan.new_attachments
            && !self.rename_in_metadata(new_dir, &mut changes).await?
        {
            plan = self.plan_move(path.as_ref(), false).await?;
            changes = self.link_changes_of(&plan).await?;
        }
        if changes.own_edits.is_some() && self.has_unsaved_changes() {
            return Err(AccessLibraryError::UnsavedChanges(
                self.absolute_path.clone(),
            ));
        }
        // Do this first, since the document depends on it if the attachments directory is renamed
        match changes.own_edits.take() {
            Some(edits) => {
                edits.apply().await?;
                if let Err(e) = self.carry_out(plan).await {
                    if let Err(e) = replace_file(&edits.path, &edits.content).await {
                        error!("Could not undo the changes to {:?}: {e}", edits.path);
                    }
                    return Err(e);
                }
                // Load it again on next use
                self.text = Default::default();
            }
            None => self.carry_out(plan).await?,
        }

        let failed = changes.apply_edits().await;
        Ok((changes, failed))
    }

    /// Adds what is needed to rename the attachments directory to `new_dir` in the metadata. Returns
    /// `false` if something would still need the old name.
    async fn rename_in_metadata(
        &self,
        new_dir: &str,
        changes: &mut LinkChanges,
    ) -> Result<bool, AccessLibraryError> {
        let edits = self.metadata_file_edits(changes.own_edits.take()).await?;
        if self.needs_old_attachments_name(changes, &edits) {
            return Ok(false);
        }
        changes.own_edits = Some(edits.with_attachments(new_dir)?);
        Ok(true)
    }

    /// Edits for the file holding the metadata, which start with `edits` of the text, if any.
    pub(super) async fn metadata_file_edits(
        &self,
        edits: Option<FileEdits>,
    ) -> Result<FileEdits, AccessLibraryError> {
        if let Some(edits) = edits {
            return Ok(edits);
        }
        let path = self.sidecar_path().unwrap_or(&self.absolute_path);
        Ok(FileEdits {
            source: self.path().to_path_buf(),
            path: path.to_path_buf(),
            content: fs::read_to_string(path).await?,
            replacements: Vec::new(),
        })
    }

    /// Whether something would still need the name of the attachments directory after `edits` to the
    /// file of this document.
    pub(super) fn needs_old_attachments_name(
        &self,
        changes: &LinkChanges,
        edits: &FileEdits,
    ) -> bool {
        let old_dir = self.metadata.attachments.as_deref().unwrap_or_default();
        let prefix = format!("{old_dir}/").to_lowercase();
        // It may be used in ways that are not recognized as links, such as HTML
        let count = |text: &str| decode(text).to_lowercase().matches(&prefix).count();
        let replaced = edits.replacements.iter();
        let updated: usize = replaced
            .map(|(range, _)| count(&edits.content[range.clone()]))
            .sum();
        count(&edits.content) > updated || changes.manual.iter().any(|l| count(&l.target) > 0)
    }

    async fn link_changes_of(&self, plan: &MovePlan) -> Result<LinkChanges, AccessLibraryError> {
        let root = self.collection.path();
        let before = FileIndex::read(root).await?;
        let relinker = Relinker {
            root,
            before: &before,
            after: &before.after(&plan.moves),
            moves: &plan.moves,
        };
        let mut changes = LinkChanges::default();

        changes.own_edits = relinker.search(self, &plan.new_path, &mut changes).await?;
        self.search_documents(&relinker, Some(&self.absolute_path), &mut changes)
            .await?;
        Ok(changes)
    }

    /// Searches all documents of the collection except for the one at `except`.
    pub(super) async fn search_documents(
        &self,
        relinker: &Relinker<'_>,
        except: Option<&Path>,
        changes: &mut LinkChanges,
    ) -> Result<(), AccessLibraryError> {
        let root = self.collection.path();
        let mut documents = self.collection.root().read_recursive().await?;
        while let Some(other) = documents.next_entry().await? {
            if except == Some(&other.absolute_path) {
                continue;
            }
            match relinker.search(&other, &other.absolute_path, changes).await {
                Ok(edits) => changes.edits.extend(edits),
                Err(_) => changes.unreadable.push(other.path().to_path_buf()),
            }
        }
        let skipped = documents.skipped().iter();
        changes
            .unreadable
            .extend(skipped.map(|path| path.strip_prefix(root).unwrap_or(path).to_path_buf()));

        changes.updates.sort_by(|a, b| a.source.cmp(&b.source));
        changes.manual.sort_by(|a, b| a.source.cmp(&b.source));
        changes.unreadable.sort();
        Ok(())
    }

    pub(super) fn has_unsaved_changes(&self) -> bool {
        // Changing anything requires loading the text first
        self.text.get().is_some_and(|text| {
            let export = text.current.export(&mut self.metadata.doc_parts.clone());
            HashValue::from(&export.unwrap_or_default()) != text.saved.text
                || self.metadata != text.saved.metadata
        })
    }

    /// Links in metadata fields that are not ours.
    fn metadata_links(&self) -> Vec<Link> {
        fn visit(value: &Value, links: &mut Vec<Link>) {
            match value {
                Value::String(text) => links.extend(text.to_markdown(WITH_MILESTONES).links()),
                Value::Sequence(values) => values.iter().for_each(|v| visit(v, links)),
                Value::Mapping(fields) => fields.values().for_each(|v| visit(v, links)),
                Value::Tagged(tagged) => visit(&tagged.value, links),
                Value::Null | Value::Bool(_) | Value::Number(_) => {}
            }
        }
        let mut links = Vec::new();
        let fields = self.metadata.other_fields.values();
        fields.for_each(|value| visit(value, &mut links));
        links
    }
}

pub(super) struct Relinker<'a> {
    /// Absolute path of the collection.
    pub root: &'a Path,
    pub before: &'a FileIndex,
    pub after: &'a FileIndex,
    /// The old and new paths of files and directories. Links to the old ones should lead to the new
    /// ones.
    pub moves: &'a [(PathBuf, PathBuf)],
}

enum Outcome {
    Unchanged,
    Update(String),
    Manual(ManualLinkReason),
}

impl Relinker<'_> {
    /// Adds the links in `document`, which will be at `new_path`, to `changes`. Returns the edits
    /// needed to update its text. If this fails, `changes` stays as it is.
    pub async fn search(
        &self,
        document: &Document,
        new_path: &Path,
        changes: &mut LinkChanges,
    ) -> Result<Option<FileEdits>, AccessLibraryError> {
        let old_path = &document.absolute_path;
        let source = new_path.strip_prefix(self.root).unwrap_or(new_path);
        let content = match document.markdown_file() {
            Some(path) => fs::read_to_string(path).await?,
            None => String::new(),
        };
        let text = front_matter::split(&content).1;
        let text_start = content.len() - text.len();
        let mut replacements = Vec::new();
        let mut seen = HashSet::new();

        let searchable = blank_markers(text, document.metadata.doc_parts.as_deref());
        for (link, range) in searchable.to_markdown(WITH_MILESTONES).links_with_ranges() {
            // Several links can share one definition, as in `[a][x] [b][x]`
            if let Some(range) = &range
                && !seen.insert(range.start)
            {
                continue;
            }
            let before = range.as_ref().map(|range| &text[..range.start]);
            let in_angle_brackets = before.is_some_and(|before| before.ends_with('<'));
            let outcome = self.check(&link, in_angle_brackets, old_path, new_path);
            let reason = match (outcome, range) {
                (Outcome::Unchanged, _) => continue,
                (Outcome::Update(new_target), Some(range)) => {
                    changes.updates.push(LinkUpdate {
                        source: source.to_path_buf(),
                        old_target: link.target.clone(),
                        new_target: new_target.clone(),
                    });
                    let range = text_start + range.start..text_start + range.end;
                    replacements.push((range, new_target));
                    continue;
                }
                (Outcome::Update(_), None) => ManualLinkReason::Unsupported,
                (Outcome::Manual(reason), _) => reason,
            };
            changes.manual.push(ManualLink {
                source: source.to_path_buf(),
                target: link.target.clone(),
                reason,
            });
        }
        for link in document.metadata_links() {
            let reason = match self.check(&link, false, old_path, new_path) {
                Outcome::Unchanged => continue,
                Outcome::Update(_) => ManualLinkReason::InMetadata,
                Outcome::Manual(reason) => reason,
            };
            changes.manual.push(ManualLink {
                source: source.to_path_buf(),
                target: link.target,
                reason,
            });
        }
        Ok(document
            .markdown_file()
            .filter(|_| !replacements.is_empty())
            .map(|path| FileEdits {
                source: source.to_path_buf(),
                path: path.to_path_buf(),
                content: content.clone(),
                replacements,
            }))
    }

    /// Checks `link` in the document that is moved from `old_source` to `new_source`, which are the
    /// same for all documents but one.
    fn check(
        &self,
        link: &Link,
        in_angle_brackets: bool,
        old_source: &Path,
        new_source: &Path,
    ) -> Outcome {
        let mut find: fn(&FileIndex, &Path, &Link, &Path) -> Vec<PathBuf> = FileIndex::find;
        let mut old_files = find(self.before, self.root, link, old_source);
        if old_files.is_empty() && cfg!(any(windows, target_os = "macos")) {
            find = FileIndex::find_ignoring_case;
            old_files = find(self.before, self.root, link, old_source);
        }
        let expected: HashSet<_> = old_files.iter().map(|path| self.new_path(path)).collect();
        let leads_to_expected = |target: &str| {
            let link = Link {
                target: target.to_string(),
                is_wiki: link.is_wiki,
            };
            let files = find(self.after, self.root, &link, new_source);
            files.into_iter().collect::<HashSet<_>>() == expected
        };
        // This includes links that lead to a new file by chance, but were broken before
        if expected.is_empty() || leads_to_expected(&link.target) {
            return Outcome::Unchanged;
        }
        let [old_file] = &old_files[..] else {
            return Outcome::Manual(ManualLinkReason::Ambiguous);
        };
        let new_file = self.new_path(old_file);
        let candidates = if link.is_wiki {
            self.wiki_targets(&link.target, old_file, &new_file, new_source)
        } else {
            self.markdown_targets(
                &link.target,
                in_angle_brackets,
                old_file,
                &new_file,
                new_source,
            )
        };
        match candidates.into_iter().find(|t| leads_to_expected(t)) {
            Some(target) => Outcome::Update(target),
            None => Outcome::Manual(ManualLinkReason::Unsupported),
        }
    }

    fn new_path(&self, path: &Path) -> PathBuf {
        new_path(self.moves, path)
    }

    /// The names in the path of `file` within the collection. `None` if it is outside, or if a name is
    /// not valid Unicode.
    fn names_from_root<'a>(&self, file: &'a Path) -> Option<Vec<&'a str>> {
        let path = file.strip_prefix(self.root).ok()?;
        path.components().map(|c| c.as_os_str().to_str()).collect()
    }

    /// Ways to write a wiki link to `new_file`, in the style of `old_target` as far as possible, with
    /// the best one first.
    fn wiki_targets(
        &self,
        old_target: &str,
        old_file: &Path,
        new_file: &Path,
        new_source: &Path,
    ) -> Vec<String> {
        let (old_path, heading) = split_heading(old_target);
        let trimmed = old_path.trim();
        let (Some(old_names), Some(new_names)) = (
            self.names_from_root(old_file),
            self.names_from_root(new_file),
        ) else {
            return Vec::new();
        };

        let paths: Vec<String> = if trimmed.starts_with("./") || trimmed.starts_with("../") {
            let path = relative_path(new_source, new_file);
            path.map(|path| with_dot(&path)).into_iter().collect()
        } else if trimmed.starts_with('/') {
            vec![format!("/{}", new_names.join("/"))]
        } else {
            let count = trimmed.split('/').count();
            let is_full_path = count > 1 && count == old_names.len();
            let shortest = if is_full_path { new_names.len() } else { count };
            (shortest.min(new_names.len())..=new_names.len())
                .map(|count| new_names[new_names.len() - count..].join("/"))
                .collect()
        };
        let omits_extension = omits_extension(trimmed, old_file);
        with_extension_variants(paths, omits_extension)
            .into_iter()
            // These would end the link
            .filter(|path| !path.contains(['[', ']', '|']))
            .map(|path| old_path.replacen(trimmed, &path, 1) + heading)
            .collect()
    }

    /// Like [`Self::wiki_targets`], for Markdown links.
    fn markdown_targets(
        &self,
        old_target: &str,
        in_angle_brackets: bool,
        old_file: &Path,
        new_file: &Path,
        new_source: &Path,
    ) -> Vec<String> {
        let (old_path, suffix) = split_suffix(old_target);
        let path = if old_path.starts_with('/') {
            let names = self.names_from_root(new_file);
            names.map(|names| format!("/{}", names.join("/")))
        } else {
            let path = relative_path(new_source, new_file);
            path.map(|path| match old_path.starts_with("./") {
                true => with_dot(&path),
                false => path,
            })
        };
        let decoded = percent_encoding::percent_decode_str(old_path).decode_utf8_lossy();
        let slash = if old_path.ends_with('/') { "/" } else { "" };
        let omits_extension = omits_extension(decoded.trim_end_matches('/'), old_file);
        with_extension_variants(path.into_iter().collect(), omits_extension)
            .into_iter()
            .map(|path| encode(&path, in_angle_brackets) + slash + suffix)
            .collect()
    }
}

/// Where `path` will be after `moves`, which can include one of its parent directories.
fn new_path(moves: &[(PathBuf, PathBuf)], path: &Path) -> PathBuf {
    let moved = moves.iter().find_map(|(from, to)| {
        let rest = path.strip_prefix(from).ok()?;
        // Joining an empty path would add a separator
        Some(match rest.as_os_str().is_empty() {
            true => to.clone(),
            false => to.join(rest),
        })
    });
    moved.unwrap_or_else(|| path.to_path_buf())
}

/// Splits off the heading of a wiki link, including `#`.
fn split_heading(target: &str) -> (&str, &str) {
    target.split_at(target.find('#').unwrap_or(target.len()))
}

/// Whether `target`, which leads to `file`, leaves out the extension `.md`.
fn omits_extension(target: &str, file: &Path) -> bool {
    let name = |path: &Path| path.file_name().map(|n| n.to_string_lossy().to_lowercase());
    let target = Path::new(target);
    // Targets such as `..` have no name
    target.file_name().is_some() && name(target) != name(file)
}

/// If the extension should be omitted, this adds variants without it, which come first.
fn with_extension_variants(paths: Vec<String>, omit: bool) -> Vec<String> {
    let mut variants = Vec::new();
    if omit {
        let short = paths.iter().filter_map(|path| path.strip_suffix(".md"));
        variants.extend(short.map(str::to_string));
    }
    variants.extend(paths);
    variants
}

/// The path of `file` relative to the folder of `source`, with `/` as the separator.
fn relative_path(source: &Path, file: &Path) -> Option<String> {
    let folder: Vec<Component> = source.parent()?.components().collect();
    let file: Vec<Component> = file.components().collect();
    let common = folder.iter().zip(&file).take_while(|(a, b)| a == b).count();
    if common == 0 {
        return None;
    }
    let mut names = vec![".."; folder.len() - common];
    for component in &file[common..] {
        names.push(component.as_os_str().to_str()?);
    }
    if names.is_empty() {
        names.push(".");
    }
    Some(names.join("/"))
}

fn with_dot(path: &str) -> String {
    match path.starts_with("../") {
        true => path.to_string(),
        false => format!("./{path}"),
    }
}

/// Encodes what would not be taken as part of the path in a Markdown link. Other characters are left
/// readable.
fn encode(path: &str, in_angle_brackets: bool) -> String {
    let mut encoded = String::new();
    for c in path.chars() {
        let needs_encoding = match c {
            '%' | '#' | '?' | '<' | '>' | '\\' | '&' | '|' | ':' => true,
            ' ' | '(' | ')' => !in_angle_brackets,
            c => c.is_ascii_control(),
        };
        if needs_encoding {
            encoded.push_str(&format!("%{:02X}", u32::from(c)));
        } else {
            encoded.push(c);
        }
    }
    encoded
}

/// Decodes what links in Markdown or HTML may have encoded.
fn decode(text: &str) -> String {
    let mut text = text.to_string();
    for (entity, c) in [
        ("&lt;", "<"),
        ("&gt;", ">"),
        ("&quot;", "\""),
        ("&#39;", "'"),
        ("&apos;", "'"),
        ("&amp;", "&"),
    ] {
        text = text.replace(entity, c);
    }
    let decoded = percent_encoding::percent_decode_str(&text);
    decoded.decode_utf8_lossy().into_owned()
}

/// The files of a collection, for finding out where links lead. All paths are absolute.
pub(super) struct FileIndex {
    files: HashSet<PathBuf>,
    folders: HashSet<PathBuf>,
    /// The same files by their name in lowercase.
    by_name: HashMap<String, Vec<PathBuf>>,
}

impl FileIndex {
    /// Leaves out folders that cannot be read.
    pub async fn read(root: &Path) -> Result<Self, std::io::Error> {
        let mut files = HashSet::new();
        let mut folders = HashSet::new();
        let mut unread = vec![root.to_path_buf()];
        while let Some(folder) = unread.pop() {
            let mut entries = match fs::read_dir(&folder).await {
                Ok(entries) => entries,
                Err(e) if folder != root => {
                    warn!("Skipping {}: {e}", folder.display());
                    continue;
                }
                Err(e) => return Err(e),
            };
            while let Some(entry) = entries.next_entry().await? {
                if entry.file_name() == COLLECTION_CONFIG_DIR {
                    continue;
                }
                if entry.file_type().await?.is_dir() {
                    unread.push(entry.path());
                } else {
                    files.insert(entry.path());
                }
            }
            folders.insert(folder);
        }
        Ok(Self::new(files, folders))
    }

    fn new(files: HashSet<PathBuf>, folders: HashSet<PathBuf>) -> Self {
        let mut by_name: HashMap<_, Vec<_>> = HashMap::new();
        for file in &files {
            let name = lowercase(file).pop().unwrap_or_default();
            by_name.entry(name).or_default().push(file.clone());
        }
        Self {
            files,
            folders,
            by_name,
        }
    }

    fn after(&self, moves: &[(PathBuf, PathBuf)]) -> Self {
        let new_paths = |paths: &HashSet<PathBuf>| {
            let paths = paths.iter();
            paths.map(|path| new_path(moves, path)).collect()
        };
        Self::new(new_paths(&self.files), new_paths(&self.folders))
    }

    pub fn with_copies(&self, copies: &[(PathBuf, PathBuf)]) -> Self {
        let mut new = self.after(copies);
        new.files.extend(self.files.iter().cloned());
        new.folders.extend(self.folders.iter().cloned());
        Self::new(new.files, new.folders)
    }

    /// The files that `link` can lead to if it is in the document at `source`. There can only be
    /// several if it is a wiki link.
    fn find(&self, root: &Path, link: &Link, source: &Path) -> Vec<PathBuf> {
        if link.is_wiki {
            return self.find_wiki(root, &link.target, source);
        }
        let Some(path) = resolve(root, relative_to(root, source), &link.target) else {
            return Vec::new();
        };
        let exists = |path: &PathBuf| {
            self.files.contains(path)
                || self.folders.contains(path)
                // Files outside of the collection are not in the index
                || !path.starts_with(root) && path.exists()
        };
        let candidates = [path.clone(), with_md(&path)];
        candidates.into_iter().find(exists).into_iter().collect()
    }

    /// Like [`Self::find`], but Markdown links may differ from the name of the file in their case.
    fn find_ignoring_case(&self, root: &Path, link: &Link, source: &Path) -> Vec<PathBuf> {
        if link.is_wiki {
            return self.find_wiki(root, &link.target, source);
        }
        match resolve(root, relative_to(root, source), &link.target) {
            Some(path) => self.at(&path),
            None => Vec::new(),
        }
    }

    /// Finds wiki links as described for `[[note]]` and `[[folder/note]]`: an exact path from the
    /// root of the collection is preferred, and otherwise it can be the last part of any path.
    fn find_wiki(&self, root: &Path, target: &str, source: &Path) -> Vec<PathBuf> {
        let target = split_heading(target).0.trim();
        if target.starts_with("./") || target.starts_with("../") {
            let path = source.parent().and_then(|folder| join(folder, target));
            return path.map(|path| self.at(&path)).unwrap_or_default();
        }
        let is_absolute = target.starts_with('/');
        let target = target.trim_start_matches('/');
        if target.is_empty() {
            return Vec::new();
        }
        let files = self.at(&root.join(target));
        if is_absolute || !files.is_empty() {
            return files;
        }
        let find_end = |end: &Path| {
            let end = lowercase(end);
            self.named(&end)
                .filter(|file| lowercase(relative_to(root, file)).ends_with(&end))
                .cloned()
                .collect::<Vec<_>>()
        };
        let files = find_end(Path::new(target));
        match files.is_empty() {
            true => find_end(&with_md(Path::new(target))),
            false => files,
        }
    }

    /// The files at `path`, or else at `path` with the extension `.md`, ignoring case.
    fn at(&self, path: &Path) -> Vec<PathBuf> {
        let find = |path: &Path| {
            let path = lowercase(path);
            self.named(&path)
                .filter(|file| lowercase(file) == path)
                .cloned()
                .collect::<Vec<_>>()
        };
        let files = find(path);
        match files.is_empty() {
            true => find(&with_md(path)),
            false => files,
        }
    }

    /// The files with the same name as `path`, given by its components in lowercase.
    fn named(&self, path: &[String]) -> impl Iterator<Item = &PathBuf> {
        let files = path.last().and_then(|name| self.by_name.get(name));
        files.into_iter().flatten()
    }
}

fn relative_to<'a>(root: &Path, path: &'a Path) -> &'a Path {
    path.strip_prefix(root).unwrap_or(path)
}

fn lowercase(path: &Path) -> Vec<String> {
    path.components()
        .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::{
        Collection, OnTextConflict,
        fs_test_utils::{TempTree, fs_tree},
    };

    async fn open_doc(dir: &TempTree<'_>, name: &str) -> Document {
        let collection = Collection::open(dir.join("")).await.unwrap();
        collection.document(name).await.unwrap()
    }

    /// Moves a document and updates all links.
    async fn move_doc(dir: &TempTree<'_>, from: &str, to: &str) -> LinkChanges {
        let mut doc = open_doc(dir, from).await;
        let (changes, failed) = doc.move_and_update_links(to).await.unwrap();
        assert!(failed.is_empty(), "{failed:?}");
        changes
    }

    async fn read_file(dir: &TempTree<'_>, name: &str) -> String {
        fs::read_to_string(dir.join(name)).await.unwrap()
    }

    fn manual(source: &str, target: &str, reason: ManualLinkReason) -> ManualLink {
        ManualLink {
            source: source.split('/').collect(),
            target: target.to_string(),
            reason,
        }
    }

    #[tokio::test]
    async fn rename_updates_markdown_links_in_their_style() {
        let dir = TempTree::new(fs_tree! {
            "note.md" => "text",
            "index.md" => "[a](note.md) [b](./note.md#heading) [c](/note.md \"title\") [d](note) ![e](note.md)",
            "folder" => {
                "index.md" => "[a](../note.md)",
            },
        })
        .await
        .unwrap();
        move_doc(&dir, "note.md", "new.md").await;
        assert_eq!(
            read_file(&dir, "index.md").await,
            "[a](new.md) [b](./new.md#heading) [c](/new.md \"title\") [d](new) ![e](new.md)"
        );
        assert_eq!(read_file(&dir, "folder/index.md").await, "[a](../new.md)");
    }

    #[tokio::test]
    async fn rename_updates_wiki_links_in_their_style() {
        let dir = TempTree::new(fs_tree! {
            "folder" => {
                "note.md" => "text",
                "index.md" => "[[./note]]",
            },
            "index.md" => "[[Note]] [[note.md]] [[note#Heading|text]] ![[folder/note]] [[/folder/note]] [[ note ]]",
            "table.md" => "| a |\n|---|\n| [[note\\|text]] |\n",
        })
        .await
        .unwrap();
        move_doc(&dir, "folder/note.md", "folder/new.md").await;
        assert_eq!(
            read_file(&dir, "index.md").await,
            "[[new]] [[new.md]] [[new#Heading|text]] ![[folder/new]] [[/folder/new]] [[ new ]]"
        );
        assert_eq!(read_file(&dir, "folder/index.md").await, "[[./new]]");
        assert_eq!(
            read_file(&dir, "table.md").await,
            "| a |\n|---|\n| [[new\\|text]] |\n"
        );
    }

    #[tokio::test]
    async fn move_updates_only_links_that_would_break() {
        let dir = TempTree::new(fs_tree! {
            "a" => {
                "note.md" => "text",
            },
            "b" => {},
            "index.md" => "[[note]] [[a/note]] [x](a/note.md) [y](missing.md) [[missing]] [z](https://example.com/a/note.md)",
        })
        .await
        .unwrap();
        let changes = move_doc(&dir, "a/note.md", "b/note.md").await;
        assert_eq!(
            read_file(&dir, "index.md").await,
            "[[note]] [[b/note]] [x](b/note.md) [y](missing.md) [[missing]] [z](https://example.com/a/note.md)"
        );
        assert_eq!(changes.updates.len(), 2);
        assert_eq!(changes.manual, []);
    }

    #[tokio::test]
    async fn move_updates_relative_links_in_the_document() {
        let dir = TempTree::new(fs_tree! {
            "note.md" => "[a](other.md) [b](folder/x.md) [c](/other.md) [d](#heading) [e](note.md) [[./other]]",
            "other.md" => "text",
            "folder" => {
                "x.md" => "text",
            },
        })
        .await
        .unwrap();
        move_doc(&dir, "note.md", "folder/note.md").await;
        assert_eq!(
            read_file(&dir, "folder/note.md").await,
            "[a](../other.md) [b](x.md) [c](/other.md) [d](#heading) [e](note.md) [[../other]]"
        );
    }

    #[tokio::test]
    async fn wiki_links_keep_their_meaning_despite_name_clash() {
        let dir = TempTree::new(fs_tree! {
            "a" => {
                "note.md" => "text",
            },
            "b" => {
                "draft.md" => "text",
            },
            "index.md" => "[[note]] [[draft]]",
        })
        .await
        .unwrap();
        move_doc(&dir, "b/draft.md", "b/note.md").await;
        assert_eq!(read_file(&dir, "index.md").await, "[[a/note]] [[b/note]]");
    }

    #[tokio::test]
    async fn wiki_link_prefers_exact_path_from_the_root() {
        let dir = TempTree::new(fs_tree! {
            "note.md" => "text",
            "folder" => {
                "note.md" => "text",
                "index.md" => "[[note]] [[folder/note]]",
            },
        })
        .await
        .unwrap();
        move_doc(&dir, "note.md", "new.md").await;
        assert_eq!(
            read_file(&dir, "folder/index.md").await,
            "[[new]] [[folder/note]]"
        );
    }

    #[tokio::test]
    async fn ambiguous_wiki_links_are_left_alone() {
        let dir = TempTree::new(fs_tree! {
            "a" => {
                "note.md" => "text",
            },
            "b" => {
                "note.md" => "text",
            },
            "index.md" => "[[note]]",
        })
        .await
        .unwrap();
        let changes = move_doc(&dir, "a/note.md", "a/new.md").await;
        assert_eq!(read_file(&dir, "index.md").await, "[[note]]");
        assert_eq!(
            changes.manual,
            [manual("index.md", "note", ManualLinkReason::Ambiguous)]
        );
    }

    #[tokio::test]
    async fn links_to_source_sidecar_and_attachments_are_updated() {
        let dir = TempTree::new(fs_tree! {
            "scan.pdf" => "%PDF",
            "scan.md" => "---\nsidecar_for: pdf\ntext: sidecar\nattachments: scan_files\n---\n![](scan_files/a.png) [x](index.md)",
            "scan_files" => {
                "a.png" => "a",
            },
            "index.md" => "[a](scan.pdf) [b](scan.md) [[scan]] ![](scan_files/a.png) ![[a.png]]",
            "folder" => {},
        })
        .await
        .unwrap();
        move_doc(&dir, "scan.pdf", "folder/new.pdf").await;
        assert_eq!(
            read_file(&dir, "index.md").await,
            "[a](folder/new.pdf) [b](folder/new.md) [[new]] ![](folder/new_files/a.png) ![[a.png]]"
        );
        assert_eq!(
            read_file(&dir, "folder/new.md").await,
            "---\nsidecar_for: pdf\ntext: sidecar\nattachments: new_files\n---\n![](new_files/a.png) [x](../index.md)"
        );
    }

    #[tokio::test]
    async fn attachments_directory_is_renamed_with_its_document() {
        let dir = TempTree::new(fs_tree! {
            "scan.txt" => "text",
            "scan.md" => "---\nsidecar_for: txt\ntext: source\n# comment\nattachments: scan_files\n---\n",
            "scan_files" => {
                "a.png" => "a",
            },
        })
        .await
        .unwrap();
        let mut doc = open_doc(&dir, "scan.txt").await;
        doc.move_and_update_links("new.txt").await.unwrap();
        assert!(dir.join("new_files/a.png").exists());
        assert!(!dir.join("scan_files").exists());
        assert_eq!(
            read_file(&dir, "new.md").await,
            "---\nsidecar_for: txt\ntext: source\n# comment\nattachments: new_files\n---\n"
        );
        // The open document knows about it
        let path = doc.write_attachment("b.png", b"b").await.unwrap();
        assert_eq!(path, Path::new("new_files").join("b.png"));
        doc.save(OnTextConflict::Fail).await.unwrap();
    }

    #[tokio::test]
    async fn attachments_directory_uses_other_name_if_first_is_taken() {
        let dir = TempTree::new(fs_tree! {
            "note.md" => "---\nattachments: note_files\n---\n![](note_files/a.png)",
            "note_files" => {
                "a.png" => "a",
            },
            "new_files" => {
                "mine.txt" => "mine",
            },
        })
        .await
        .unwrap();
        move_doc(&dir, "note.md", "new.md").await;
        assert_eq!(
            read_file(&dir, "new.md").await,
            "---\nattachments: new.md_files\n---\n![](new.md_files/a.png)"
        );
        assert!(dir.join("new.md_files/a.png").exists());
        assert!(dir.join("new_files/mine.txt").exists());
    }

    /// Renames `note.md`, whose attachments directory is `attachments`, and checks that the directory
    /// keeps its name.
    async fn assert_directory_keeps_its_name(dir: &TempTree<'_>, attachments: &str) {
        let before = read_file(dir, "note.md").await;
        move_doc(dir, "note.md", "new.md").await;
        assert_eq!(read_file(dir, "new.md").await, before);
        assert!(dir.join(attachments).join("a.png").exists());
    }

    #[tokio::test]
    async fn attachments_directory_with_custom_name_keeps_it() {
        let dir = TempTree::new(fs_tree! {
            "note.md" => "---\nattachments: images\n---\n![](images/a.png)",
            "images" => {
                "a.png" => "a",
            },
        })
        .await
        .unwrap();
        assert_directory_keeps_its_name(&dir, "images").await;
    }

    #[tokio::test]
    async fn attachments_directory_keeps_its_name_if_all_new_names_are_taken() {
        let dir = TempTree::new(fs_tree! {
            "note.md" => "---\nattachments: note_files\n---\n![](note_files/a.png)",
            "note_files" => {
                "a.png" => "a",
            },
            "new_files" => {},
            "new.md_files" => {},
        })
        .await
        .unwrap();
        assert_directory_keeps_its_name(&dir, "note_files").await;
    }

    #[tokio::test]
    async fn nothing_is_moved_if_old_and_new_names_of_attachments_directory_are_taken() {
        const NOTE: &str = "---\nattachments: note_files\n---\n![](note_files/a.png)";
        let dir = TempTree::new(fs_tree! {
            "note.md" => NOTE,
            "note_files" => {
                "a.png" => "a",
            },
            "folder" => {
                "new_files" => {},
                "new.md_files" => {},
                "note_files" => {},
            },
        })
        .await
        .unwrap();
        let mut doc = open_doc(&dir, "note.md").await;
        let result = doc.move_and_update_links("folder/new.md").await;
        assert!(
            matches!(result, Err(AccessLibraryError::FileAlreadyExists(_))),
            "{result:?}"
        );
        assert_eq!(read_file(&dir, "note.md").await, NOTE);
        assert!(dir.join("note_files/a.png").exists());
    }

    #[tokio::test]
    async fn shared_attachments_directory_keeps_its_name() {
        const NOTE: &str = "---\nattachments: note_files\n---\n![](note_files/a.png)";
        let dir = TempTree::new(fs_tree! {
            "note.md" => NOTE,
            "copy.md" => NOTE,
            "note_files" => {
                "a.png" => "a",
            },
        })
        .await
        .unwrap();
        assert_directory_keeps_its_name(&dir, "note_files").await;
        assert_eq!(read_file(&dir, "copy.md").await, NOTE);
    }

    #[tokio::test]
    async fn attachments_directory_keeps_its_name_if_links_cannot_be_updated() {
        for link in [
            "<img src=\"note_files/a.png\">",
            "![](note\\_files/a.png)",
            "![](note_files/a.png) `note_files/a.png`",
        ] {
            let dir = TempTree::new(fs_tree! {
                "note.md" => { format!("---\nattachments: note_files\n---\n{link}") },
                "note_files" => {
                    "a.png" => "a",
                },
            })
            .await
            .unwrap();
            assert_directory_keeps_its_name(&dir, "note_files").await;
        }
    }

    #[tokio::test]
    async fn nothing_is_changed_if_the_document_cannot_be_moved_after_updating_it() {
        const NOTE: &str = "---\nattachments: images\n---\n[x](index.md) ![](images/a.png)";
        let dir = TempTree::new(fs_tree! {
            "note.md" => NOTE,
            "images" => {
                "a.png" => "a",
            },
            "index.md" => "[x](note.md)",
        })
        .await
        .unwrap();
        // The directory cannot be moved into itself
        let mut doc = open_doc(&dir, "note.md").await;
        let result = doc.move_and_update_links("images/note.md").await;
        assert!(
            matches!(result, Err(AccessLibraryError::Io(_))),
            "{result:?}"
        );
        assert_eq!(read_file(&dir, "note.md").await, NOTE);
        assert_eq!(read_file(&dir, "index.md").await, "[x](note.md)");
    }

    #[tokio::test]
    async fn special_characters_are_encoded_where_needed() {
        let dir = TempTree::new(fs_tree! {
            "note.md" => "text",
            "index.md" => "[a](note.md) [b](<note.md>) [[note]]",
        })
        .await
        .unwrap();
        move_doc(&dir, "note.md", "50% (für mich).md").await;
        assert_eq!(
            read_file(&dir, "index.md").await,
            "[a](50%25%20%28für%20mich%29.md) [b](<50%25 (für mich).md>) [[50% (für mich)]]"
        );
        // The new links must be understood as well
        move_doc(&dir, "50% (für mich).md", "note.md").await;
        assert_eq!(
            read_file(&dir, "index.md").await,
            "[a](note.md) [b](<note.md>) [[note]]"
        );
    }

    #[tokio::test]
    async fn links_that_cannot_be_written_are_left_alone() {
        let dir = TempTree::new(fs_tree! {
            "my_note.md" => "text",
            "escaped.md" => "[x](my\\_note.md)",
            "wiki.md" => "[[my_note]]",
        })
        .await
        .unwrap();
        // `#` in a wiki link starts the heading
        let changes = move_doc(&dir, "my_note.md", "c#.md").await;
        assert_eq!(read_file(&dir, "escaped.md").await, "[x](my\\_note.md)");
        assert_eq!(read_file(&dir, "wiki.md").await, "[[my_note]]");
        assert_eq!(
            changes.manual,
            [
                manual("escaped.md", "my_note.md", ManualLinkReason::Unsupported),
                manual("wiki.md", "my_note", ManualLinkReason::Unsupported),
            ]
        );
    }

    #[tokio::test]
    async fn everything_but_the_targets_stays_as_it_is() {
        let dir = TempTree::new(fs_tree! {
            "note.md" => "text",
            "index.md" => "---\r\n# comment\r\nup:   'x'\r\n---\r\n\r\n* [note.md][n]  \r\n+ [n], `[[note]]`\r\n\r\n```\r\n[[note]]\r\n```\r\n[n]:  note.md\r\n",
        })
        .await
        .unwrap();
        let changes = move_doc(&dir, "note.md", "new.md").await;
        assert_eq!(
            read_file(&dir, "index.md").await,
            "---\r\n# comment\r\nup:   'x'\r\n---\r\n\r\n* [note.md][n]  \r\n+ [n], `[[note]]`\r\n\r\n```\r\n[[note]]\r\n```\r\n[n]:  new.md\r\n"
        );
        assert_eq!(changes.updates.len(), 1);
    }

    #[tokio::test]
    async fn links_before_and_after_part_markers_are_updated() {
        const NOTE: &str = "---\ndoc_parts: part\n---\n[a](note.md)\n<milestone unit=\"part\" n=\"1\"/>\n[b](note.md) [c](note.md)\n<milestone unit=\"part\" n=\"2\"/>\n[d](note.md)\n";
        let dir = TempTree::new(fs_tree! {
            "note.md" => "text",
            "index.md" => NOTE,
        })
        .await
        .unwrap();
        assert!(
            open_doc(&dir, "index.md")
                .await
                .text()
                .await
                .unwrap()
                .parts()
                .len()
                > 1
        );
        move_doc(&dir, "note.md", "new.md").await;
        assert_eq!(
            read_file(&dir, "index.md").await,
            NOTE.replace("note.md", "new.md")
        );
    }

    #[tokio::test]
    async fn moved_document_can_be_used_after_updating_its_links() {
        let dir = TempTree::new(fs_tree! {
            "note.md" => "[x](other.md)",
            "other.md" => "text",
            "folder" => {},
        })
        .await
        .unwrap();
        let mut doc = open_doc(&dir, "note.md").await;
        doc.text().await.unwrap();
        doc.move_and_update_links("folder/note.md").await.unwrap();

        let mut text = doc.text_mut().await.unwrap();
        let mut parts = text.parts_mut();
        parts.next().unwrap().content_mut().push_str(" more");
        drop(parts);
        doc.save(OnTextConflict::Fail).await.unwrap();
        assert_eq!(
            read_file(&dir, "folder/note.md").await,
            "[x](../other.md) more"
        );
    }

    #[tokio::test]
    async fn unsaved_changes_prevent_updating_links_in_the_document() {
        let dir = TempTree::new(fs_tree! {
            "note.md" => "[x](other.md)",
            "other.md" => "text",
            "folder" => {},
        })
        .await
        .unwrap();
        let mut doc = open_doc(&dir, "note.md").await;
        let mut text = doc.text_mut().await.unwrap();
        let mut parts = text.parts_mut();
        parts.next().unwrap().content_mut().push_str(" more");
        drop(parts);

        let result = doc.move_and_update_links("folder/note.md").await;
        assert!(
            matches!(result, Err(AccessLibraryError::UnsavedChanges(_))),
            "{result:?}"
        );
        assert_eq!(read_file(&dir, "note.md").await, "[x](other.md)");
    }

    #[tokio::test]
    async fn links_in_metadata_are_only_listed() {
        const NOTE: &str =
            "---\nup: \"[[note]]\"\nrelated:\n- \"[x](note.md)\"\n- note.md\n---\ntext";
        let dir = TempTree::new(fs_tree! {
            "note.md" => "text",
            "index.md" => NOTE,
        })
        .await
        .unwrap();
        let changes = move_doc(&dir, "note.md", "new.md").await;
        assert_eq!(read_file(&dir, "index.md").await, NOTE);
        assert_eq!(
            changes.manual,
            [
                manual("index.md", "note", ManualLinkReason::InMetadata),
                manual("index.md", "note.md", ManualLinkReason::InMetadata),
            ]
        );
    }

    #[tokio::test]
    async fn only_markdown_is_updated() {
        let dir = TempTree::new(fs_tree! {
            "note.md" => "text",
            "script.txt" => "if [[note]]",
        })
        .await
        .unwrap();
        let changes = move_doc(&dir, "note.md", "new.md").await;
        assert_eq!(read_file(&dir, "script.txt").await, "if [[note]]");
        assert_eq!(changes.updates, []);
    }

    #[tokio::test]
    async fn link_changes_only_lists_them() {
        let dir = TempTree::new(fs_tree! {
            "note.md" => "[x](index.md)",
            "index.md" => "[x](note.md)",
            "bad.md" => b"\xff [x](note.md)",
            "folder" => {},
        })
        .await
        .unwrap();
        let doc = open_doc(&dir, "note.md").await;
        let changes = doc.link_changes("folder/note.md").await.unwrap();
        let update = |source: &str, old: &str, new: &str| LinkUpdate {
            source: source.split('/').collect(),
            old_target: old.to_string(),
            new_target: new.to_string(),
        };
        assert_eq!(
            changes.updates,
            [
                update("folder/note.md", "index.md", "../index.md"),
                update("index.md", "note.md", "folder/note.md"),
            ]
        );
        assert_eq!(changes.unreadable, [Path::new("bad.md")]);
        assert_eq!(read_file(&dir, "note.md").await, "[x](index.md)");
        assert_eq!(read_file(&dir, "index.md").await, "[x](note.md)");
    }

    #[tokio::test]
    async fn no_links_are_changed_if_the_move_fails() {
        let dir = TempTree::new(fs_tree! {
            "note.md" => "text",
            "taken.md" => "text",
            "index.md" => "[x](note.md)",
        })
        .await
        .unwrap();
        let mut doc = open_doc(&dir, "note.md").await;
        let result = doc.move_and_update_links("taken.md").await;
        assert!(
            matches!(result, Err(AccessLibraryError::FileAlreadyExists(_))),
            "{result:?}"
        );
        assert_eq!(read_file(&dir, "index.md").await, "[x](note.md)");
    }

    #[tokio::test]
    async fn failed_update_does_not_stop_the_others() {
        let dir = TempTree::new(fs_tree! {
            "note.md" => "text",
            "a.md" => "[x](note.md)",
            "b.md" => "[x](note.md)",
        })
        .await
        .unwrap();
        let path = dir.join("a.md");
        let mut permissions = std::fs::metadata(&path).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&path, permissions.clone()).unwrap();

        let mut doc = open_doc(&dir, "note.md").await;
        let (_, failed) = doc.move_and_update_links("new.md").await.unwrap();
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        std::fs::set_permissions(&path, permissions).unwrap();

        let failed: Vec<_> = failed.into_iter().map(|(path, _)| path).collect();
        assert_eq!(failed, [Path::new("a.md")]);
        assert_eq!(read_file(&dir, "a.md").await, "[x](note.md)");
        assert_eq!(read_file(&dir, "b.md").await, "[x](new.md)");
        assert!(dir.join("new.md").exists());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn changing_the_case_updates_links() {
        let dir = TempTree::new(fs_tree! {
            "note.md" => "text",
            "index.md" => "[x](note.md) [[note]]",
        })
        .await
        .unwrap();
        move_doc(&dir, "note.md", "Note.md").await;
        // Wiki links ignore the case anyway
        assert_eq!(read_file(&dir, "index.md").await, "[x](Note.md) [[note]]");
    }

    #[tokio::test]
    async fn move_updates_links_to_files_outside_of_the_collection() {
        let dir = TempTree::new(fs_tree! {
            "outside.md" => "text",
            "collection" => {
                COLLECTION_CONFIG_DIR => {},
                "note.md" => "[x](../outside.md)",
                "folder" => {},
            },
        })
        .await
        .unwrap();
        let collection = Collection::open(dir.join("collection")).await.unwrap();
        let mut doc = collection.document("note.md").await.unwrap();
        doc.move_and_update_links("folder/note.md").await.unwrap();
        assert_eq!(
            read_file(&dir, "collection/folder/note.md").await,
            "[x](../../outside.md)"
        );
    }

    #[tokio::test]
    async fn query_is_kept() {
        let dir = TempTree::new(fs_tree! {
            "a.md" => "![](img/x.png?raw=true) [](index.md?a#b)",
            "img" => {
                "x.png" => "x",
            },
            "index.md" => "text",
            "sub" => {},
        })
        .await
        .unwrap();
        move_doc(&dir, "a.md", "sub/a.md").await;
        assert_eq!(
            read_file(&dir, "sub/a.md").await,
            "![](../img/x.png?raw=true) [](../index.md?a#b)"
        );
    }

    #[tokio::test]
    async fn attachments_directory_keeps_its_name_if_html_has_it_in_another_form() {
        for (name, link) in [
            ("my scan", "my%20scan_files/a.png"),
            ("a & b", "a &amp; b_files/a.png"),
            ("a & b", "a%20&amp;%20b_files/a.png"),
        ] {
            let dir = TempTree::new(fs_tree! {}).await.unwrap();
            let files = format!("{name}_files");
            let note = format!("---\nattachments: {files}\n---\n<img src=\"{link}\">");
            fs::write(dir.join(format!("{name}.md")), &note)
                .await
                .unwrap();
            fs::create_dir(dir.join(&files)).await.unwrap();
            fs::write(dir.join(&files).join("a.png"), "a")
                .await
                .unwrap();

            move_doc(&dir, &format!("{name}.md"), "new.md").await;
            assert_eq!(read_file(&dir, "new.md").await, note);
            assert!(dir.join(&files).join("a.png").exists());
        }
    }

    #[tokio::test]
    async fn files_are_replaced_as_a_whole() {
        let dir = TempTree::new(fs_tree! {
            "note.md" => "[x](index.md)",
            "index.md" => "[x](note.md)",
            "sub" => {},
        })
        .await
        .unwrap();
        // These show whether a file is overwritten, which could fail halfway
        for name in ["note", "index"] {
            let link = dir.join(format!("{name}.old"));
            std::fs::hard_link(dir.join(format!("{name}.md")), link).unwrap();
        }
        move_doc(&dir, "note.md", "sub/note.md").await;
        assert_eq!(read_file(&dir, "sub/note.md").await, "[x](../index.md)");
        assert_eq!(read_file(&dir, "note.old").await, "[x](index.md)");
        assert_eq!(read_file(&dir, "index.md").await, "[x](sub/note.md)");
        assert_eq!(read_file(&dir, "index.old").await, "[x](note.md)");
        let names = std::fs::read_dir(dir.join("")).unwrap();
        // No temporary files are left
        assert_eq!(names.count(), 4);
    }

    /// Forbids or allows everyone to list the files in `folder`.
    fn set_readable(folder: &Path, readable: bool) {
        #[cfg(windows)]
        {
            let args = match readable {
                true => ["/remove:d", "*S-1-1-0"],
                false => ["/deny", "*S-1-1-0:(RD)"],
            };
            let folder = std::path::absolute(folder).unwrap();
            let folder = folder.to_str().unwrap().trim_start_matches(r"\\?\");
            let output = std::process::Command::new("icacls")
                .arg(folder)
                .args(args)
                .output();
            assert!(output.unwrap().status.success());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if readable { 0o755 } else { 0o000 };
            std::fs::set_permissions(folder, std::fs::Permissions::from_mode(mode)).unwrap();
        }
    }

    #[tokio::test]
    async fn unreadable_folders_are_reported_and_do_not_prevent_moving() {
        let dir = TempTree::new(fs_tree! {
            "note.md" => "text",
            "index.md" => "[x](note.md)",
            "private" => {
                "a.md" => "text",
            },
        })
        .await
        .unwrap();
        set_readable(&dir.join("private"), false);
        // There is nothing to test for users who can read everything
        let is_unreadable = std::fs::read_dir(dir.join("private")).is_err();
        let mut doc = open_doc(&dir, "note.md").await;
        let result = doc.move_and_update_links("new.md").await;
        // So that it can be deleted
        set_readable(&dir.join("private"), true);

        let (changes, _) = result.unwrap();
        if is_unreadable {
            assert_eq!(changes.unreadable, [Path::new("private")]);
        }
        assert_eq!(read_file(&dir, "index.md").await, "[x](new.md)");
    }

    #[tokio::test]
    async fn links_directly_after_part_markers_are_updated() {
        let dir = TempTree::new(fs_tree! {
            "doc.md" => "---\ndoc_parts: page\n---\n<milestone unit=\"page\" n=\"1\"/>\n[a](note.md)\n<milestone unit=\"page\" n=\"2\"/>\n[b][n] [[note]]\n\n[n]: note.md\n",
            "note.md" => "text",
        })
        .await
        .unwrap();
        move_doc(&dir, "note.md", "new.md").await;
        assert_eq!(
            read_file(&dir, "doc.md").await,
            "---\ndoc_parts: page\n---\n<milestone unit=\"page\" n=\"1\"/>\n[a](new.md)\n<milestone unit=\"page\" n=\"2\"/>\n[b][n] [[new]]\n\n[n]: new.md\n"
        );
    }
}
