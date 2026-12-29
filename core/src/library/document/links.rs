//! Finding links between documents.
//!
//! This covers links and images in Markdown syntax, and wiki links. HTML is not searched.

use std::path::{Component, Path, PathBuf};

use percent_encoding::percent_decode_str;
use tokio::fs;

use super::Document;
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
                    .filter(|backlink| self.is_target_of(backlink)),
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

    /// Whether `backlink` leads to this document or to one of its attachments.
    ///
    /// After [`Self::move_to`], this tells which of the earlier backlinks still work.
    pub fn is_target_of(&self, backlink: &Backlink) -> bool {
        let root = self.collection.path();
        let target = &backlink.link.target;
        let mut files = [Some(self.absolute_path.as_path()), self.sidecar_path()]
            .into_iter()
            .flatten();
        if backlink.link.is_wiki {
            return files
                .any(|file| is_wiki_target(file.strip_prefix(root).unwrap_or(file), target));
        }
        let Some(path) = resolve(root, &backlink.source, target) else {
            return false;
        };
        files.any(|file| file == path || file == with_md(&path))
            || self
                .attachments_dir()
                .is_some_and(|dir| path.starts_with(dir))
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
            if !fs::try_exists(&path).await? && !fs::try_exists(with_md(&path)).await? {
                broken.push(link);
            }
        }
        Ok(broken)
    }

    async fn links(&self) -> Result<Vec<Link>, AccessLibraryError> {
        let text = self.text().await?;
        let parts = text.parts();
        Ok(parts
            .flat_map(|part| part.content().to_markdown(WITH_MILESTONES).links())
            .collect())
    }
}

/// The absolute path that `target` leads to if used in the document at `source`, which is a path
/// within the collection at `root`. `None` if it does not lead to a file. Targets starting with `/`
/// are relative to the collection.
fn resolve(root: &Path, source: &Path, target: &str) -> Option<PathBuf> {
    let target = target.split('#').next().unwrap_or_default();
    if target.is_empty() || has_scheme(target) {
        return None;
    }
    let target = percent_decode_str(target).decode_utf8_lossy();
    let mut path = root.to_path_buf();
    if let Some(parent) = source.parent()
        && !target.starts_with('/')
    {
        path.push(parent);
    }
    for component in Path::new(target.trim_start_matches('/')).components() {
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
fn with_md(path: &Path) -> PathBuf {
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

/// Whether a wiki link to `target` can mean the file at `path` within the collection. Such links
/// give only the name, or the last part of the path, and leave out the extension of Markdown files.
fn is_wiki_target(path: &Path, target: &str) -> bool {
    let target = target.split('#').next().unwrap_or_default().trim();
    let names = |path: &Path| -> Vec<String> {
        path.components()
            .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
            .collect()
    };
    let target = Path::new(target.trim_start_matches('/'));
    let path = names(path);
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
        })
        .await
        .unwrap();
        assert_eq!(
            sources(&open_doc(&dir, "notes/note.md").await).await,
            ["alias.md", "embedded.md", "name.md"]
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

    /// The targets of backlinks to the document at `from` that no longer work after moving it.
    async fn broken_by_move(dir: &TempTree<'_>, from: &str, to: &str) -> Vec<String> {
        let mut doc = open_doc(dir, from).await;
        let backlinks = doc.backlinks().await.unwrap();
        doc.move_to(to).await.unwrap();
        let broken = backlinks.links.into_iter().filter(|b| !doc.is_target_of(b));
        broken.map(|b| b.link.target).collect()
    }

    #[tokio::test]
    async fn moving_breaks_only_wiki_links_that_name_the_folder() {
        let dir = TempTree::new(fs_tree! {
            "notes" => {
                "note.md" => "text",
            },
            "index.md" => "[[note]] [[notes/note]] [x](notes/note.md)",
        })
        .await
        .unwrap();
        assert_eq!(
            broken_by_move(&dir, "notes/note.md", "note.md").await,
            ["notes/note", "notes/note.md"]
        );
    }

    #[tokio::test]
    async fn renaming_does_not_break_links_to_attachments() {
        let dir = TempTree::new(fs_tree! {
            "scan.pdf" => "%PDF",
            "scan.md" => SCAN_SIDECAR,
            "scan_files" => {
                "a.png" => "a",
            },
            "index.md" => "[x](scan.pdf) [[scan]] ![](scan_files/a.png)",
        })
        .await
        .unwrap();
        assert_eq!(
            broken_by_move(&dir, "scan.pdf", "report.pdf").await,
            ["scan.pdf", "scan"]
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
}
