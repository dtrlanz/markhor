//! Copying documents.

use std::path::{Path, PathBuf};

use tokio::{
    fs::{self, OpenOptions},
    io,
};
use tracing::{error, instrument};

use super::{
    Document, LinkChanges, attachments,
    cache::Cache,
    relink::{FileEdits, FileIndex, Relinker},
    write_new_file,
};
use crate::library::AccessLibraryError;

/// The result of [`Document::copy_to`].
#[derive(Debug)]
pub struct DocumentCopy {
    pub document: Document,
    /// Links in other documents that no longer lead to the same file, because a name is now
    /// ambiguous. They are left as they are, see [`Self::update_links`]. This also lists links in the
    /// copy that have to be updated by hand.
    pub link_changes: LinkChanges,
}

impl DocumentCopy {
    /// Updates links in other documents so that they lead to the same files as before the document
    /// was copied. Returns the documents whose links could not be updated.
    pub async fn update_links(&mut self) -> Vec<(PathBuf, AccessLibraryError)> {
        self.link_changes.apply_edits().await
    }
}

struct AttachmentsCopy {
    old_dir: PathBuf,
    /// As stored in the metadata.
    new_name: String,
    new_dir: PathBuf,
}

impl Document {
    /// Copies the document, so that the path of the copy is `path`, as in [`Self::move_to`].
    ///
    /// This also copies the sidecar, the attachments directory and the cache. The copy gets an
    /// attachments directory of its own. Its links are adjusted so that they lead to the same files,
    /// or to the new ones if they are part of the copy.
    ///
    /// # Errors
    ///
    /// Returns an error in the same cases as [`Self::move_to`], if there are unsaved changes, or if
    /// there is no name left for the attachments directory. In case of an error, no copy is left
    /// behind.
    #[instrument(skip(self, path), fields(from = %self.path().display(), to = %path.as_ref().display()), err(level = "debug"))]
    pub async fn copy_to(
        &self,
        path: impl AsRef<Path>,
    ) -> Result<DocumentCopy, AccessLibraryError> {
        if self.has_unsaved_changes() {
            return Err(AccessLibraryError::UnsavedChanges(
                self.absolute_path.clone(),
            ));
        }
        let (new_path, _, files) = self.plan_files(path.as_ref()).await?;
        for (_, to) in &files {
            if fs::try_exists(to).await? {
                return Err(AccessLibraryError::FileAlreadyExists(to.clone()));
            }
        }

        let root = self.collection.path();
        let before = FileIndex::read(root).await?;
        let mut attachments = self.plan_attachments_copy(&new_path, false).await?;
        let (mut paths, mut edits, mut own_changes);
        loop {
            paths = files.clone();
            paths.extend(
                attachments
                    .iter()
                    .map(|a| (a.old_dir.clone(), a.new_dir.clone())),
            );
            let after = before.with_copies(&paths);
            let relinker = Relinker {
                root,
                before: &before,
                after: &after,
                moves: &paths,
            };
            own_changes = LinkChanges::default();
            edits = relinker.search(self, &new_path, &mut own_changes).await?;

            let old_name = self.metadata.attachments.as_deref().unwrap_or_default();
            let Some(copy) = attachments.as_ref().filter(|a| a.new_name != old_name) else {
                break;
            };
            let metadata_edits = self.metadata_file_edits(edits.take()).await?;
            if self.needs_old_attachments_name(&own_changes, &metadata_edits) {
                // Use it if possible, which it is not in the same folder
                let other = self.plan_attachments_copy(&new_path, true).await?;
                if other.as_ref().is_some_and(|a| a.new_name == old_name) {
                    attachments = other;
                    continue;
                }
            }
            edits = Some(metadata_edits.with_attachments(&copy.new_name)?);
            break;
        }

        let after = before.with_copies(&paths);
        let mut link_changes = LinkChanges::default();
        let relinker = Relinker {
            root,
            before: &before,
            after: &after,
            moves: &[],
        };
        // This includes the original
        self.search_documents(&relinker, None, &mut link_changes)
            .await?;
        link_changes.manual.extend(own_changes.manual);

        let mut created = Vec::new();
        let result = self
            .create_copy(&files, attachments.as_ref(), edits, &mut created)
            .await;
        let result = match result {
            Ok(()) => {
                Cache::copy(&self.absolute_path, &new_path, &self.collection).await;
                Document::open(self.collection.clone(), &new_path).await
            }
            Err(e) => Err(e),
        };
        match result {
            Ok(document) => Ok(DocumentCopy {
                document,
                link_changes,
            }),
            Err(e) => {
                remove_all(&created).await;
                Err(e)
            }
        }
    }

    async fn plan_attachments_copy(
        &self,
        new_path: &Path,
        prefer_old_name: bool,
    ) -> Result<Option<AttachmentsCopy>, AccessLibraryError> {
        let Some(dir) = &self.metadata.attachments else {
            return Ok(None);
        };
        let new_name =
            attachments::name_for_copy(dir, &self.absolute_path, new_path, prefer_old_name).await?;
        Ok(Some(AttachmentsCopy {
            old_dir: attachments::absolute_dir(&self.absolute_path, dir),
            new_dir: attachments::absolute_dir(new_path, &new_name),
            new_name,
        }))
    }

    /// Adds everything it creates to `created`, even if it fails.
    async fn create_copy(
        &self,
        files: &[(PathBuf, PathBuf)],
        attachments: Option<&AttachmentsCopy>,
        edits: Option<FileEdits>,
        created: &mut Vec<PathBuf>,
    ) -> Result<(), AccessLibraryError> {
        if let Some(AttachmentsCopy {
            old_dir, new_dir, ..
        }) = attachments
            && fs::try_exists(old_dir).await?
        {
            copy_dir(old_dir, new_dir, created).await?;
        }
        // The source comes last, so that it never appears without its metadata
        for (from, to) in files.iter().rev() {
            match edits.as_ref().filter(|edits| edits.path == *from) {
                Some(edits) => {
                    write_new_file(to, edits.new_content().await?.as_bytes()).await?;
                    created.push(to.clone());
                }
                None => copy_file(from, to, created).await?,
            }
        }
        Ok(())
    }
}

/// Copies a file without overwriting another one.
async fn copy_file(
    from: &Path,
    to: &Path,
    created: &mut Vec<PathBuf>,
) -> Result<(), AccessLibraryError> {
    let mut source = fs::File::open(from).await?;
    let mut options = OpenOptions::new();
    let file = options.write(true).create_new(true).open(to).await;
    let mut file = file.map_err(|e| match e.kind() {
        io::ErrorKind::AlreadyExists => AccessLibraryError::FileAlreadyExists(to.to_path_buf()),
        _ => e.into(),
    })?;
    created.push(to.to_path_buf());
    io::copy(&mut source, &mut file).await?;
    io::AsyncWriteExt::flush(&mut file).await?;
    Ok(())
}

/// Copies a directory to `to`, which must not exist yet.
async fn copy_dir(
    from: &Path,
    to: &Path,
    created: &mut Vec<PathBuf>,
) -> Result<(), AccessLibraryError> {
    // Read everything first, in case the new directory is inside the old one
    let mut dirs = vec![PathBuf::new()];
    let mut files = Vec::new();
    let mut idx = 0;
    while let Some(dir) = dirs.get(idx).cloned() {
        let mut entries = fs::read_dir(from.join(&dir)).await?;
        while let Some(entry) = entries.next_entry().await? {
            let path = dir.join(entry.file_name());
            match entry.file_type().await?.is_dir() {
                true => dirs.push(path),
                false => files.push(path),
            }
        }
        idx += 1;
    }

    if let Some(parent) = to.parent() {
        // The name can be a path, such as `attachments/note`
        let mut missing = Vec::new();
        for ancestor in parent.ancestors() {
            if fs::try_exists(ancestor).await? {
                break;
            }
            missing.push(ancestor.to_path_buf());
        }
        for dir in missing.into_iter().rev() {
            fs::create_dir(&dir).await?;
            created.push(dir);
        }
    }
    for dir in dirs {
        // Joining an empty path would add a separator
        let dir = match dir.as_os_str().is_empty() {
            true => to.to_path_buf(),
            false => to.join(dir),
        };
        fs::create_dir(&dir).await?;
        created.push(dir);
    }
    for file in files {
        copy_file(&from.join(&file), &to.join(&file), created).await?;
    }
    Ok(())
}

/// Removes the given files and directories, which must be in the order in which they were created.
/// Directories that others have added files to are kept.
async fn remove_all(created: &[PathBuf]) {
    for path in created.iter().rev() {
        let result = match fs::metadata(path).await {
            Ok(metadata) if metadata.is_dir() => fs::remove_dir(path).await,
            _ => fs::remove_file(path).await,
        };
        if let Err(e) = result {
            error!("Could not remove {path:?} after copying failed: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::{
        CACHE_DIR, COLLECTION_CONFIG_DIR, Collection, ManualLinkReason, OnTextConflict,
        fs_test_utils::{TempTree, fs_tree},
    };

    const SCAN_SIDECAR: &str = "---\nsidecar_for: pdf\ntext: sidecar\nattachments: scan_files\n---\n![](scan_files/a.png) [x](index.md) [self](scan.pdf)";

    async fn open_doc(dir: &TempTree<'_>, name: &str) -> Document {
        let collection = Collection::open(dir.join("")).await.unwrap();
        collection.document(name).await.unwrap()
    }

    async fn copy_doc(
        dir: &TempTree<'_>,
        from: &str,
        to: &str,
    ) -> Result<DocumentCopy, AccessLibraryError> {
        open_doc(dir, from).await.copy_to(to).await
    }

    async fn read_file(dir: &TempTree<'_>, name: &str) -> String {
        fs::read_to_string(dir.join(name)).await.unwrap()
    }

    /// The paths of all files and empty directories, relative to `dir` and sorted.
    fn all_paths(dir: &TempTree<'_>) -> Vec<String> {
        fn visit(path: &Path, root: &Path, paths: &mut Vec<String>) {
            let mut entries = std::fs::read_dir(path).unwrap().peekable();
            if entries.peek().is_none() {
                let rel = path.strip_prefix(root).unwrap().to_str().unwrap();
                paths.push(rel.replace('\\', "/") + "/");
            }
            for entry in entries {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    visit(&path, root, paths);
                } else {
                    let rel = path.strip_prefix(root).unwrap().to_str().unwrap();
                    paths.push(rel.replace('\\', "/"));
                }
            }
        }
        let root = dir.join("");
        let mut paths = Vec::new();
        visit(&root, &root, &mut paths);
        paths.sort();
        paths
    }

    #[tokio::test]
    async fn copy_has_its_own_sidecar_and_attachments() {
        let dir = TempTree::new(fs_tree! {
            "scan.pdf" => "%PDF",
            "scan.md" => SCAN_SIDECAR,
            "scan_files" => {
                "a.png" => "a",
                "more" => {
                    "b.png" => "b",
                },
            },
            "index.md" => "text",
            "folder" => {},
        })
        .await
        .unwrap();
        let copy = copy_doc(&dir, "scan.pdf", "folder/new.pdf").await.unwrap();

        assert_eq!(
            all_paths(&dir),
            [
                "folder/new.md",
                "folder/new.pdf",
                "folder/new_files/a.png",
                "folder/new_files/more/b.png",
                "index.md",
                "scan.md",
                "scan.pdf",
                "scan_files/a.png",
                "scan_files/more/b.png",
            ]
        );
        assert_eq!(read_file(&dir, "scan.md").await, SCAN_SIDECAR);
        assert_eq!(
            read_file(&dir, "folder/new.md").await,
            "---\nsidecar_for: pdf\ntext: sidecar\nattachments: new_files\n---\n![](new_files/a.png) [x](../index.md) [self](new.pdf)"
        );
        assert_eq!(copy.document.path(), Path::new("folder").join("new.pdf"));
        assert_eq!(copy.link_changes.manual, []);
    }

    #[tokio::test]
    async fn attachments_added_to_the_copy_do_not_affect_the_original() {
        let dir = TempTree::new(fs_tree! {
            "note.md" => "---\nattachments: note_files\n---\n",
            "note_files" => {
                "a.png" => "a",
            },
        })
        .await
        .unwrap();
        let mut copy = copy_doc(&dir, "note.md", "copy.md").await.unwrap().document;
        copy.write_attachment("b.png", b"b").await.unwrap();
        copy.save(OnTextConflict::Fail).await.unwrap();
        assert!(dir.join("copy_files/b.png").exists());
        assert!(!dir.join("note_files/b.png").exists());
    }

    #[tokio::test]
    async fn attachments_directory_with_custom_name_keeps_it_in_another_folder() {
        const NOTE: &str = "---\nattachments: files/note\n---\n![](files/note/a.png)";
        let dir = TempTree::new(fs_tree! {
            "note.md" => NOTE,
            "files" => {
                "note" => {
                    "a.png" => "a",
                },
            },
            "folder" => {},
        })
        .await
        .unwrap();
        copy_doc(&dir, "note.md", "folder/note.md").await.unwrap();
        assert_eq!(read_file(&dir, "folder/note.md").await, NOTE);
        assert_eq!(read_file(&dir, "folder/files/note/a.png").await, "a");

        // In the same folder, the name is taken
        copy_doc(&dir, "note.md", "copy.md").await.unwrap();
        assert_eq!(
            read_file(&dir, "copy.md").await,
            "---\nattachments: copy_files\n---\n![](copy_files/a.png)"
        );
    }

    #[tokio::test]
    async fn attachments_directory_keeps_its_name_if_html_needs_it() {
        const NOTE: &str = "---\nattachments: note_files\n---\n<img src=\"note_files/a.png\">";
        let dir = TempTree::new(fs_tree! {
            "note.md" => NOTE,
            "note_files" => {
                "a.png" => "a",
            },
            "folder" => {},
        })
        .await
        .unwrap();
        copy_doc(&dir, "note.md", "folder/new.md").await.unwrap();
        assert_eq!(read_file(&dir, "folder/new.md").await, NOTE);
        assert_eq!(read_file(&dir, "folder/note_files/a.png").await, "a");
    }

    #[tokio::test]
    async fn copying_overwrites_nothing() {
        for taken in ["new.pdf", "new_files/mine.txt"] {
            let dir = TempTree::new(fs_tree! {
                "scan.pdf" => "%PDF",
                "scan.md" => SCAN_SIDECAR,
                "scan_files" => {
                    "a.png" => "a",
                },
                "new.pdf_files" => {},
            })
            .await
            .unwrap();
            let path = dir.join(taken);
            fs::create_dir_all(path.parent().unwrap()).await.unwrap();
            fs::write(&path, "mine").await.unwrap();
            let before = all_paths(&dir);

            let result = copy_doc(&dir, "scan.pdf", "new.pdf").await;
            assert!(
                matches!(
                    result,
                    Err(AccessLibraryError::FileAlreadyExists(_)
                        | AccessLibraryError::AttachmentNamesTaken(_))
                ),
                "{taken}: {result:?}"
            );
            assert_eq!(all_paths(&dir), before);
            assert_eq!(read_file(&dir, taken).await, "mine");
        }
    }

    #[tokio::test]
    async fn document_cannot_be_copied_onto_itself() {
        let dir = TempTree::new(fs_tree! {
            "note.md" => "text",
        })
        .await
        .unwrap();
        let mut targets = vec!["note.md"];
        if cfg!(windows) {
            targets.push("Note.md");
        }
        for to in targets {
            let result = copy_doc(&dir, "note.md", to).await;
            assert!(
                matches!(result, Err(AccessLibraryError::FileAlreadyExists(_))),
                "{to}: {result:?}"
            );
            assert_eq!(read_file(&dir, "note.md").await, "text");
        }
    }

    #[tokio::test]
    async fn failed_copy_leaves_nothing_behind() {
        let dir = TempTree::new(fs_tree! {
            "scan.pdf" => "%PDF",
            "scan.md" => SCAN_SIDECAR,
            "scan_files" => {
                "a.png" => "a",
            },
        })
        .await
        .unwrap();
        let before = all_paths(&dir);
        let doc = open_doc(&dir, "scan.pdf").await;
        let (new_path, _, mut files) = doc.plan_files(Path::new("new.pdf")).await.unwrap();
        // The source is copied last
        files[0].0 = dir.join("missing.pdf");
        let attachments = doc.plan_attachments_copy(&new_path, false).await.unwrap();

        let mut created = Vec::new();
        let result = doc
            .create_copy(&files, attachments.as_ref(), None, &mut created)
            .await;
        assert!(result.is_err());
        assert!(all_paths(&dir).len() > before.len());
        remove_all(&created).await;
        assert_eq!(all_paths(&dir), before);
    }

    #[tokio::test]
    async fn unsaved_changes_prevent_copying() {
        let dir = TempTree::new(fs_tree! {
            "note.md" => "old",
        })
        .await
        .unwrap();
        let mut doc = open_doc(&dir, "note.md").await;
        doc.text_mut().await.unwrap().set_text("new");
        let result = doc.copy_to("copy.md").await;
        assert!(
            matches!(result, Err(AccessLibraryError::UnsavedChanges(_))),
            "{result:?}"
        );
        assert!(!dir.join("copy.md").exists());
    }

    #[tokio::test]
    async fn links_that_become_ambiguous_are_updated_on_request() {
        let dir = TempTree::new(fs_tree! {
            "a" => {
                "note.md" => "[[note]] [x](note.md)",
            },
            "b" => {},
            "index.md" => "[[note]] [x](a/note.md)",
        })
        .await
        .unwrap();
        let mut copy = copy_doc(&dir, "a/note.md", "b/note.md").await.unwrap();
        // Each links to itself
        assert_eq!(
            read_file(&dir, "b/note.md").await,
            "[[b/note]] [x](note.md)"
        );
        assert_eq!(read_file(&dir, "a/note.md").await, "[[note]] [x](note.md)");
        assert_eq!(read_file(&dir, "index.md").await, "[[note]] [x](a/note.md)");
        assert_eq!(copy.link_changes.updates.len(), 2);

        let failed = copy.update_links().await;
        assert!(failed.is_empty(), "{failed:?}");
        assert_eq!(
            read_file(&dir, "a/note.md").await,
            "[[a/note]] [x](note.md)"
        );
        assert_eq!(
            read_file(&dir, "index.md").await,
            "[[a/note]] [x](a/note.md)"
        );
    }

    #[tokio::test]
    async fn links_in_the_copy_to_update_by_hand_are_listed() {
        let dir = TempTree::new(fs_tree! {
            "note.md" => "---\nup: \"[x](index.md)\"\n---\ntext",
            "index.md" => "text",
            "folder" => {},
        })
        .await
        .unwrap();
        let copy = copy_doc(&dir, "note.md", "folder/note.md").await.unwrap();
        let manual = &copy.link_changes.manual;
        assert_eq!(manual.len(), 1);
        assert_eq!(manual[0].source, Path::new("folder").join("note.md"));
        assert_eq!(manual[0].reason, ManualLinkReason::InMetadata);
    }

    #[tokio::test]
    async fn copy_has_its_own_cache() {
        let dir = TempTree::new(fs_tree! {
            COLLECTION_CONFIG_DIR => {
                CACHE_DIR => {
                    "note.md" => {
                        "chunks.json" => "cached",
                    },
                    "new.md" => {
                        "stale.json" => "left by an earlier new.md",
                    },
                },
            },
            "note.md" => "text",
        })
        .await
        .unwrap();
        copy_doc(&dir, "note.md", "new.md").await.unwrap();
        let cache = format!("{COLLECTION_CONFIG_DIR}/{CACHE_DIR}");
        assert_eq!(
            all_paths(&dir),
            [
                format!("{cache}/new.md/chunks.json"),
                format!("{cache}/note.md/chunks.json"),
                "new.md".to_string(),
                "note.md".to_string(),
            ]
        );
    }
}
