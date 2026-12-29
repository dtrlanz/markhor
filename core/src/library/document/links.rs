//! Finding links between documents.
//!
//! This covers links and images in Markdown syntax, and wiki links. HTML is not searched.

use std::{
    io::ErrorKind,
    path::{Component, Path, PathBuf},
};

use percent_encoding::percent_decode_str;
use tokio::fs;

use super::{Document, Storage, TextLocation, text::blank_markers};
use crate::{
    library::AccessLibraryError,
    markdown::{Link, ToMarkdown, WITH_MILESTONES},
};

/// The result of [`Document::backlinks`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Backlinks {
    /// Sorted by document, and within a document in the order of its text.
    pub links: Vec<Backlink>,
    /// Documents that could not be searched, as paths within the collection.
    pub unreadable: Vec<PathBuf>,
}

/// A link found in another document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Backlink {
    /// The document containing the link, as a path within the collection.
    pub source: PathBuf,
    pub link: Link,
}

impl Document {
    /// Finds the links in other documents of the collection that lead to this document or to one of
    /// its attachments.
    ///
    /// If a wiki link can mean several documents, it counts as a link to each of them.
    ///
    /// This reads all documents of the collection as they are on disk. It does not check whether
    /// they require more permissions than this one.
    pub async fn backlinks(&self) -> Result<Backlinks, AccessLibraryError> {
        let targets = self.link_targets().await?;
        let mut backlinks = Backlinks::default();
        let mut documents = self.collection.root().read_recursive().await?;
        while let Some(other) = documents.next_entry().await? {
            if other.absolute_path == self.absolute_path {
                continue;
            }
            let source = other.path().to_path_buf();
            let Ok(links) = other.links().await else {
                backlinks.unreadable.push(source);
                continue;
            };
            backlinks.links.extend(
                links
                    .into_iter()
                    .map(|link| Backlink {
                        source: source.clone(),
                        link,
                    })
                    .filter(|backlink| targets.contain(backlink)),
            );
        }
        let root = self.collection.path();
        let skipped = documents.skipped().iter();
        backlinks
            .unreadable
            .extend(skipped.map(|path| path.strip_prefix(root).unwrap_or(path).to_path_buf()));
        backlinks.links.sort_by(|a, b| a.source.cmp(&b.source));
        backlinks.unreadable.sort();
        Ok(backlinks)
    }

    async fn link_targets(&self) -> Result<LinkTargets<'_>, AccessLibraryError> {
        let mut files = vec![self.absolute_path.clone()];
        files.extend(self.sidecar_path().map(Path::to_path_buf));
        let attachments_dir = self.attachments_dir();
        if let Some(dir) = &attachments_dir
            && fs::try_exists(dir).await?
        {
            let mut dirs = vec![dir.clone()];
            while let Some(dir) = dirs.pop() {
                let mut entries = fs::read_dir(dir).await?;
                while let Some(entry) = entries.next_entry().await? {
                    if entry.file_type().await?.is_dir() {
                        dirs.push(entry.path());
                    } else {
                        files.push(entry.path());
                    }
                }
            }
        }
        Ok(LinkTargets {
            root: self.collection.path(),
            files,
            attachments_dir,
        })
    }

    /// The links in this document that should lead to a file but do not.
    ///
    /// Wiki links are not checked, since they do not say where the file is.
    pub async fn broken_links(&self) -> Result<Vec<Link>, AccessLibraryError> {
        let mut broken = Vec::new();
        for link in self.links().await? {
            if link.is_wiki {
                continue;
            }
            let Some(path) = resolve(self.collection.path(), self.path(), &link.target) else {
                continue;
            };
            if !exists(&path).await? && !exists(&with_md(&path)).await? {
                broken.push(link);
            }
        }
        Ok(broken)
    }

    /// The links in the text. If that is not Markdown, there are none.
    async fn links(&self) -> Result<Vec<Link>, AccessLibraryError> {
        if self.markdown_file().is_none() {
            return Ok(Vec::new());
        }
        // References can be defined in another part, so search the text as a whole
        let mut doc_parts = self.metadata.doc_parts.clone();
        let text = self.text().await?.export(&mut doc_parts);
        let text = blank_markers(&text.unwrap_or_default(), doc_parts.as_deref());
        Ok(text.to_markdown(WITH_MILESTONES).links())
    }

    /// Absolute path to the file holding the text, if that is Markdown.
    pub(super) fn markdown_file(&self) -> Option<&Path> {
        match &self.storage {
            Storage::FrontMatter => Some(&self.absolute_path),
            Storage::Sidecar {
                path,
                text: TextLocation::Sidecar,
            } => Some(path),
            Storage::Sidecar {
                text: TextLocation::Source,
                ..
            }
            | Storage::None => None,
        }
    }
}

/// Everything that a link to a document can lead to.
struct LinkTargets<'a> {
    /// Absolute path of the collection.
    root: &'a Path,
    /// Absolute paths of the source, the sidecar and the attachments.
    files: Vec<PathBuf>,
    /// Links into this directory count even if the file is missing.
    attachments_dir: Option<PathBuf>,
}

impl LinkTargets<'_> {
    fn contain(&self, backlink: &Backlink) -> bool {
        let Backlink { source, link } = backlink;
        if link.is_wiki {
            return self.files.iter().any(|file| {
                let path = file.strip_prefix(self.root).unwrap_or(file);
                is_wiki_target(path, source, &link.target)
            });
        }
        let Some(path) = resolve(self.root, source, &link.target) else {
            return false;
        };
        self.files.contains(&path)
            || self.files.contains(&with_md(&path))
            || self
                .attachments_dir
                .as_ref()
                .is_some_and(|dir| path.starts_with(dir))
    }
}

/// The absolute path that `target` leads to if used in the document at `source`, which is a path
/// within the collection at `root`. `None` if it does not lead to a file. Targets starting with `/`
/// are relative to the collection.
pub(super) fn resolve(root: &Path, source: &Path, target: &str) -> Option<PathBuf> {
    let target = split_suffix(target).0;
    if target.is_empty() || has_scheme(target) {
        return None;
    }
    let target = percent_decode_str(target).decode_utf8_lossy();
    match target.strip_prefix('/') {
        Some(target) => join(root, target),
        None => join(&root.join(source.parent()?), &target),
    }
}

/// Splits the target of a Markdown link into the path and the rest, which is a query, a heading or
/// both.
pub(super) fn split_suffix(target: &str) -> (&str, &str) {
    target.split_at(target.find(['?', '#']).unwrap_or(target.len()))
}

/// Whether there is a file at `path`, which does not have to be a valid path.
async fn exists(path: &Path) -> Result<bool, std::io::Error> {
    match fs::try_exists(path).await {
        Err(e)
            if matches!(
                e.kind(),
                ErrorKind::InvalidFilename | ErrorKind::InvalidInput
            ) =>
        {
            Ok(false)
        }
        result => result,
    }
}

/// Appends the relative path `target` to `folder`, resolving `.` and `..`.
pub(super) fn join(folder: &Path, target: &str) -> Option<PathBuf> {
    let mut path = folder.to_path_buf();
    for component in Path::new(target).components() {
        match component {
            Component::Normal(name) => path.push(name),
            Component::ParentDir => {
                path.pop();
            }
            Component::CurDir => {}
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(path)
}

/// Some editors leave out the extension of Markdown files in links.
pub(super) fn with_md(path: &Path) -> PathBuf {
    path.with_added_extension("md")
}

/// Whether `target` starts with a URL scheme. A single letter is a Windows drive instead.
fn has_scheme(target: &str) -> bool {
    target.split_once(':').is_some_and(|(scheme, _)| {
        scheme.len() > 1
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    })
}

/// Whether a wiki link to `target` in the document at `source` can mean the file at `path`, both
/// within the collection. Such links give only the name, or the last part of the path, and leave out
/// the extension of Markdown files. If they start with `./` or `../`, they are relative to `source`.
fn is_wiki_target(path: &Path, source: &Path, target: &str) -> bool {
    let target = target.split('#').next().unwrap_or_default().trim();
    let names = |path: &Path| -> Vec<String> {
        path.components()
            .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
            .collect()
    };
    let path = names(path);
    if target.starts_with("./") || target.starts_with("../") {
        let folder = source.parent().unwrap_or(Path::new(""));
        return join(folder, target)
            .is_some_and(|target| path == names(&target) || path == names(&with_md(&target)));
    }
    let target = Path::new(target.trim_start_matches('/'));
    !target.as_os_str().is_empty()
        && (path.ends_with(&names(target)) || path.ends_with(&names(&with_md(target))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::{
        Collection,
        fs_test_utils::{TempTree, fs_tree},
    };

    const SCAN_SIDECAR: &str =
        "---\nsidecar_for: pdf\ntext: sidecar\nattachments: scan_files\n---\n![](scan_files/a.png)";

    async fn open_doc(dir: &TempTree<'_>, name: &str) -> Document {
        let collection = Collection::open(dir.join("")).await.unwrap();
        collection.document(name).await.unwrap()
    }

    /// The documents that link to `doc`, with the targets as written there.
    async fn backlinks(doc: &Document) -> Vec<(String, String)> {
        let backlinks = doc.backlinks().await.unwrap();
        assert_eq!(backlinks.unreadable, [""; 0].map(PathBuf::from));
        backlinks
            .links
            .into_iter()
            .map(|b| {
                let source = b.source.to_str().unwrap().replace('\\', "/");
                (source, b.link.target)
            })
            .collect()
    }

    /// The documents that link to `doc`.
    async fn sources(doc: &Document) -> Vec<String> {
        let backlinks = backlinks(doc).await;
        backlinks.into_iter().map(|(source, _)| source).collect()
    }

    #[tokio::test]
    async fn backlinks_in_markdown_syntax() {
        let dir = TempTree::new(fs_tree! {
            "my note.md" => "[x](<my note.md>)",
            "angle.md" => "[x](<my note.md>)",
            "encoded.md" => "[x](my%20note.md#heading)",
            "image.md" => "![x](<./my note.md>)",
            "no-extension.md" => "[x](<my note>)",
            "folder" => {
                "below.md" => "[x](<../my note.md>)",
                "from-root.md" => "[x](</my note.md>)",
                "same-name.md" => "[x](<my note.md>)",
            },
            "code.md" => "`[x](<my note.md>)`",
            "web.md" => "<https://example.com/my%20note.md>",
            "unrelated.md" => "[x](angle.md)",
            "not-markdown.txt" => "[x](<my note.md>)",
        })
        .await
        .unwrap();
        assert_eq!(
            sources(&open_doc(&dir, "my note.md").await).await,
            [
                "angle.md",
                "encoded.md",
                "folder/below.md",
                "folder/from-root.md",
                "image.md",
                "no-extension.md",
            ]
        );
    }

    #[tokio::test]
    async fn backlinks_in_wiki_syntax() {
        let dir = TempTree::new(fs_tree! {
            "notes" => {
                "note.md" => "text",
            },
            "alias.md" => "[[Note#Heading|alias]]",
            "embedded.md" => "![[notes/note.md]]",
            "name.md" => "[[note]]",
            "others.md" => "[[my note]] [[other/note]]",
            "table.md" => "| a |\n|---|\n| [[note\\|text]] |",
        })
        .await
        .unwrap();
        assert_eq!(
            sources(&open_doc(&dir, "notes/note.md").await).await,
            ["alias.md", "embedded.md", "name.md", "table.md"]
        );
    }

    #[tokio::test]
    async fn ambiguous_wiki_link_counts_for_each_document() {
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
        for name in ["a/note.md", "b/note.md"] {
            assert_eq!(sources(&open_doc(&dir, name).await).await, ["index.md"]);
        }
    }

    #[tokio::test]
    async fn backlinks_to_source_sidecar_and_attachments() {
        let dir = TempTree::new(fs_tree! {
            "scan.pdf" => "%PDF",
            "scan.md" => SCAN_SIDECAR,
            "scan_files" => {
                "a.png" => "a",
            },
            "index.md" => "[source](scan.pdf) [sidecar](scan.md) [[scan]] ![](scan_files/a.png)",
        })
        .await
        .unwrap();
        let expected = ["scan.pdf", "scan.md", "scan", "scan_files/a.png"]
            .map(|target| ("index.md".to_string(), target.to_string()));
        assert_eq!(backlinks(&open_doc(&dir, "scan.pdf").await).await, expected);
    }

    #[tokio::test]
    async fn wiki_links_to_attachments() {
        let dir = TempTree::new(fs_tree! {
            "scan.pdf" => "%PDF",
            "scan.md" => SCAN_SIDECAR,
            "scan_files" => {
                "a.png" => "a",
                "more" => {
                    "b.png" => "b",
                },
            },
            "other.png" => "not an attachment",
            "index.md" => "![[a.png]] ![[scan_files/a.png]] ![[b.png]] ![[other.png]] ![[missing.png]]",
        })
        .await
        .unwrap();
        let expected = ["a.png", "scan_files/a.png", "b.png"]
            .map(|target| ("index.md".to_string(), target.to_string()));
        assert_eq!(backlinks(&open_doc(&dir, "scan.pdf").await).await, expected);
    }

    #[tokio::test]
    async fn relative_wiki_links() {
        let dir = TempTree::new(fs_tree! {
            "note.md" => "text",
            "beside.md" => "[[./note]]",
            "folder" => {
                "note.md" => "other",
                "above.md" => "[[../Note#Heading]]",
                "beside.md" => "[[./note]]",
            },
        })
        .await
        .unwrap();
        assert_eq!(
            sources(&open_doc(&dir, "note.md").await).await,
            ["beside.md", "folder/above.md"]
        );
        assert_eq!(
            sources(&open_doc(&dir, "folder/note.md").await).await,
            ["folder/beside.md"]
        );
    }

    #[tokio::test]
    async fn unreadable_documents_are_listed() {
        let dir = TempTree::new(fs_tree! {
            "note.md" => "text",
            "cannot-open.md" => b"\xff [x](note.md)",
            "folder" => {
                "cannot-read-text.md" => b"first line\n\xff [x](../note.md)",
            },
            "good.md" => "[x](note.md)",
        })
        .await
        .unwrap();
        let doc = open_doc(&dir, "note.md").await;
        let backlinks = doc.backlinks().await.unwrap();
        assert_eq!(backlinks.links.len(), 1);
        assert_eq!(
            backlinks.unreadable,
            [
                PathBuf::from("cannot-open.md"),
                Path::new("folder").join("cannot-read-text.md"),
            ]
        );
    }

    #[tokio::test]
    async fn broken_links_are_those_to_missing_files() {
        let dir = TempTree::new(fs_tree! {
            "folder" => {
                "note.md" => "[a](../other.md) [b](/other.md) [c](../other) [d](#heading) \
                    [e](https://example.com) [f](other.md) [g](/missing.md#heading)",
            },
            "other.md" => "text",
        })
        .await
        .unwrap();
        let broken = open_doc(&dir, "folder/note.md").await.broken_links().await;
        let targets: Vec<_> = broken.unwrap().into_iter().map(|l| l.target).collect();
        assert_eq!(targets, ["other.md", "/missing.md#heading"]);
    }

    #[tokio::test]
    async fn reference_can_be_defined_in_another_part() {
        let dir = TempTree::new(fs_tree! {
            "doc.md" => "---\ndoc_parts: page\n---\n<milestone unit=\"page\" n=\"1\"/>\n[a][n] [b][m]\n<milestone unit=\"page\" n=\"2\"/>\n\n[n]: note.md\n[m]: missing.md\n",
            "note.md" => "text",
        })
        .await
        .unwrap();
        let collection = Collection::open(dir.join("")).await.unwrap();
        let note = collection.document("note.md").await.unwrap();
        let backlinks = note.backlinks().await.unwrap();
        assert_eq!(backlinks.links.len(), 1);
        let doc = collection.document("doc.md").await.unwrap();
        let broken = doc.broken_links().await.unwrap();
        let broken: Vec<_> = broken.iter().map(|link| &*link.target).collect();
        assert_eq!(broken, ["missing.md"]);
    }

    #[tokio::test]
    async fn query_is_not_part_of_the_file_name() {
        let dir = TempTree::new(fs_tree! {
            "doc.md" => "[a](note.md?x=y) [b](note.md?x#h) [c](missing.md?x)",
            "note.md" => "text",
        })
        .await
        .unwrap();
        let collection = Collection::open(dir.join("")).await.unwrap();
        let note = collection.document("note.md").await.unwrap();
        assert_eq!(note.backlinks().await.unwrap().links.len(), 2);
        let doc = collection.document("doc.md").await.unwrap();
        let broken = doc.broken_links().await.unwrap();
        let broken: Vec<_> = broken.iter().map(|link| &*link.target).collect();
        assert_eq!(broken, ["missing.md?x"]);
    }

    #[tokio::test]
    async fn links_with_characters_that_file_names_cannot_have_are_broken() {
        let dir = TempTree::new(fs_tree! {
            "doc.md" => "[a](what%3F*.md) [b](a%00b.md)",
        })
        .await
        .unwrap();
        let collection = Collection::open(dir.join("")).await.unwrap();
        let doc = collection.document("doc.md").await.unwrap();
        assert_eq!(doc.broken_links().await.unwrap().len(), 2);
    }
}
