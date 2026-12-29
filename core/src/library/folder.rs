use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

use tokio::fs::{self, ReadDir};
use tracing::{debug, error, instrument, warn};

use crate::library::{AccessLibraryError, COLLECTION_CONFIG_DIR, Document, NewSource, document};
use crate::permissions::Permission;

use super::Collection;

/// Represents a directory within a Collection or another Folder,
/// which can contain Documents and other Folders.
#[derive(Debug, Clone)]
pub struct Folder {
    // Absolute path to the folder
    absolute_path: PathBuf,
    // Collection owning this document
    collection: Collection,
}

impl Folder {
    /// Creates a Folder instance. Intended for internal use.
    /// Assumes the path already points to a valid, existing directory *inside* the collection.
    pub(crate) fn new(absolute_path: PathBuf, collection: Collection) -> Self {
        Folder {
            absolute_path,
            collection,
        }
    }

    /// Returns the relative path to the folder within its collection.
    pub fn path(&self) -> &Path {
        self.absolute_path
            .strip_prefix(&self.collection.path())
            .unwrap()
    }

    /// Returns the name of the folder.
    pub fn name(&self) -> &str {
        self.absolute_path
            .file_name()
            .unwrap()
            .to_str()
            .expect("Not supported: Folder name is not valid UTF-8")
    }

    /// Returns the collection owning this folder.
    pub fn collection(&self) -> &Collection {
        &self.collection
    }

    /// Returns a stream over the entries in this folder. Each entry is either a Folder or a
    /// Document, with documents first. The collection's config directory is left out, and so are
    /// the attachments of the documents in this folder.
    pub async fn read(&self) -> Result<Read, std::io::Error> {
        self.read_except(HashSet::new()).await
    }

    /// Like [`Self::read`], but also leaves out the directories in `attachments`.
    async fn read_except(&self, attachments: HashSet<PathBuf>) -> Result<Read, std::io::Error> {
        let read_dir = fs::read_dir(&self.absolute_path).await?;
        Ok(Read {
            collection: self.collection.clone(),
            read_dir,
            folders: Vec::new(),
            attachments,
            skipped: Vec::new(),
        })
    }

    pub async fn read_recursive(&self) -> Result<ReadRecursive, std::io::Error> {
        let read = self.read().await?;
        Ok(ReadRecursive {
            vec: vec![read],
            skipped: Vec::new(),
        })
    }

    /// Opens the specified directory as a collection folder.
    ///
    /// If the directory is located inside of a persistent collection (one with a collection config
    /// directory), the directory is opened as a folder of that collection. If no such collection
    /// exists, the directory is opened as the root folder of a transient collection. See
    /// [`Collection::is_persistent`].
    ///
    /// # Errors
    ///
    /// Returns an error if the directory cannot be opened or does not exist.
    pub async fn open(path: impl AsRef<Path>) -> Result<Self, AccessLibraryError> {
        let path = std::path::absolute(path)?;
        match Collection::open(&path).await {
            Ok(collection) => Ok(collection.root()),
            Err(AccessLibraryError::InCollection(collection)) => {
                debug!("In collection: {:?}", collection);
                let collection = Collection::open(collection).await?;
                debug!("Opened collection: {:?}", collection);
                collection.folder(path).await
            }
            Err(e) => Err(e),
        }
    }

    /// Creates a document named `name` in this folder.
    ///
    /// `required_permissions` are the permissions needed to access the document. `None` uses the
    /// collection default, and `Some(&[])` makes the document unrestricted.
    pub async fn create_document<'a>(
        &self,
        name: impl AsRef<str>,
        source: NewSource<'a>,
        required_permissions: Option<&[Permission]>,
    ) -> Result<Document, AccessLibraryError> {
        let name = name.as_ref();
        if name.contains(std::path::MAIN_SEPARATOR) {
            todo!(
                "Handle error or otherwise handle situation where document name contains path separator"
            );
        }
        let path = self.absolute_path.join(name);
        Document::create(self.collection.clone(), &path, source, required_permissions).await
    }

    /// Fails if [`Self::create_document`] could not create a document named `name`, because it or
    /// its metadata already exists or because there is no file name left for its metadata.
    ///
    /// This is useful before doing expensive work to produce the document.
    pub async fn check_new_document(
        &self,
        name: impl AsRef<str>,
    ) -> Result<(), AccessLibraryError> {
        document::check_new_document(&self.absolute_path.join(name.as_ref())).await
    }

    /// Fails if there would be no place for the attachments of a new document named `name`, because
    /// all names that their directory could have are taken.
    pub async fn check_new_attachments(
        &self,
        name: impl AsRef<str>,
    ) -> Result<(), AccessLibraryError> {
        document::check_new_attachments(&self.absolute_path.join(name.as_ref())).await
    }

    /// Opens the folder with the specified name.
    ///
    /// # Errors
    ///
    /// Returns an error if the folder cannot be opened or does not exist.
    pub async fn folder(&self, name: impl AsRef<Path>) -> Result<Folder, AccessLibraryError> {
        let path = name.as_ref();
        let absolute_path = if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.absolute_path.join(path)
        };
        open_folder(absolute_path, self.collection.clone()).await
    }

    /// Opens the document with the specified name.
    ///
    /// # Errors
    ///
    /// Returns an error if the document cannot be opened or does not exist.
    #[instrument(skip(self), fields(folder_path = %self.absolute_path.display(), name = %name.as_ref().display()))]
    pub async fn document(&self, name: impl AsRef<Path>) -> Result<Document, AccessLibraryError> {
        let path = name.as_ref();
        let absolute_path = if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.absolute_path.join(path)
        };
        Document::open(self.collection.clone(), &absolute_path).await
    }
}

async fn open_folder(
    absolute_path: PathBuf,
    collection: Collection,
) -> Result<Folder, AccessLibraryError> {
    // Check if path exists and all that
    let absolute_path = fs::canonicalize(&absolute_path).await.map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            AccessLibraryError::DirectoryNotFound(absolute_path)
        } else {
            AccessLibraryError::Io(e)
        }
    })?;
    // Check if path is inside of collection
    if !absolute_path.starts_with(&collection.path()) {
        return Err(AccessLibraryError::NotInCollection(absolute_path));
    }
    // Check if path points to a directory
    let path_metadata = fs::metadata(&absolute_path).await?;
    if !path_metadata.is_dir() {
        return Err(AccessLibraryError::NotADirectory(absolute_path));
    }
    // All good
    Ok(Folder {
        absolute_path,
        collection,
    })
}

#[derive(Debug)]
pub struct Read {
    collection: Collection,
    read_dir: ReadDir,
    /// Directories found so far. They are returned after all documents, since any of the documents
    /// may name one as its attachments directory.
    folders: Vec<PathBuf>,
    /// Directories to leave out, because a document read so far, or one in a parent folder, keeps
    /// its attachments there.
    attachments: HashSet<PathBuf>,
    /// Absolute paths of files and folders left out because they could not be opened.
    skipped: Vec<PathBuf>,
}

impl Read {
    /// Absolute paths of the files and folders left out so far because they could not be opened.
    pub(super) fn skipped(&self) -> &[PathBuf] {
        &self.skipped
    }

    pub async fn next_entry(&mut self) -> Result<Option<ReadEntry>, AccessLibraryError> {
        while let Some(entry) = self.read_dir.next_entry().await? {
            let path = entry.path();
            let metadata = entry.metadata().await?;
            if metadata.is_dir() {
                if entry.file_name() != COLLECTION_CONFIG_DIR {
                    self.folders.push(path);
                }
                continue;
            }
            if !metadata.is_file() {
                // Ignore other types of entries (symlinks, etc.)
                continue;
            }
            match Document::open(self.collection.clone(), &path).await {
                Ok(document) => {
                    self.attachments.extend(document.attachments_dir());
                    return Ok(Some(ReadEntry::Document(document)));
                }
                Err(AccessLibraryError::IsSidecar { path, source_path }) => {
                    if !fs::try_exists(&source_path).await? {
                        warn!(
                            "Skipping {}: it holds the metadata of {}, which is missing",
                            path.display(),
                            source_path.display()
                        );
                    }
                }
                // A bad file must not stop the listing of its siblings.
                Err(e) => {
                    error!("Skipping {}: {e}", path.display());
                    self.skipped.push(path);
                }
            }
        }
        while let Some(path) = self.folders.pop() {
            if !self.attachments.contains(&path) {
                match open_folder(path.clone(), self.collection.clone()).await {
                    Ok(folder) => return Ok(Some(ReadEntry::Folder(folder))),
                    Err(e) => {
                        error!("Skipping {}: {e}", path.display());
                        self.skipped.push(path);
                    }
                }
            }
        }
        Ok(None)
    }

    pub async fn into_vec(mut self) -> Result<Vec<ReadEntry>, AccessLibraryError> {
        let mut entries = vec![];
        while let Some(entry) = self.next_entry().await? {
            entries.push(entry);
        }
        Ok(entries)
    }
}

#[derive(Debug)]
pub enum ReadEntry {
    Folder(Folder),
    Document(Document),
}

#[derive(Debug)]
pub struct ReadRecursive {
    vec: Vec<Read>,
    skipped: Vec<PathBuf>,
}

impl ReadRecursive {
    /// Absolute paths of the files and folders left out so far because they could not be opened.
    pub(super) fn skipped(&self) -> &[PathBuf] {
        &self.skipped
    }

    pub async fn next_entry(&mut self) -> Result<Option<Document>, AccessLibraryError> {
        while let Some(read) = self.vec.last_mut() {
            match read.next_entry().await? {
                Some(entry) => match entry {
                    ReadEntry::Folder(folder) => {
                        // A document's attachments can be more than one level below it
                        let attachments = read.attachments.clone();
                        match folder.read_except(attachments).await {
                            Ok(read) => self.vec.push(read),
                            Err(e) => {
                                error!("Skipping {}: {e}", folder.absolute_path.display());
                                self.skipped.push(folder.absolute_path);
                            }
                        }
                    }
                    ReadEntry::Document(document) => {
                        return Ok(Some(document));
                    }
                },
                None => {
                    self.skipped.append(&mut read.skipped);
                    self.vec.pop();
                }
            }
        }
        Ok(None)
    }

    pub async fn into_vec(mut self) -> Result<Vec<Document>, AccessLibraryError> {
        let mut entries = vec![];
        while let Some(entry) = self.next_entry().await? {
            entries.push(entry);
        }
        Ok(entries)
    }
}

#[cfg(test)]
mod tests {
    use crate::library::COLLECTION_CONFIG_DIR;
    use crate::library::fs_test_utils::{TempTree, fs_tree};

    use super::*;

    #[tokio::test]
    async fn listing_skips_bad_documents() {
        let dir = TempTree::new(fs_tree! {
            "good.md" => "hello",
            "bad.md" => "---\nmime: text/markdown\nrequired_permissions: [no-such-permission]\n---\nhello",
            "broken.md" => b"\xff\xfe",
        })
        .await
        .unwrap();
        let collection = Collection::open(&dir).await.unwrap();

        let docs = collection
            .root()
            .read_recursive()
            .await
            .unwrap()
            .into_vec()
            .await
            .unwrap();
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].path(), "good.md");
    }

    #[tokio::test]
    async fn listing_includes_notes_but_not_sidecars() {
        const SIDECAR: &str =
            "---\nsidecar_for: pdf\ntext: sidecar\nmime: application/pdf\n---\ntext";
        let dir = TempTree::new(fs_tree! {
            "foo.pdf" => b"%PDF",
            "foo.md" => SIDECAR,
            "note.pdf" => b"%PDF",
            "note.md" => "my note",
            "note.pdf.md" => SIDECAR,
            "orphan.md" => SIDECAR,
        })
        .await
        .unwrap();
        let collection = Collection::open(&dir).await.unwrap();

        let read = collection.root().read_recursive().await.unwrap();
        let docs = read.into_vec().await.unwrap();
        let mut paths: Vec<_> = docs
            .iter()
            .map(|doc| doc.path().to_str().unwrap())
            .collect();
        paths.sort();
        assert_eq!(paths, ["foo.pdf", "note.md", "note.pdf"]);
    }

    /// The paths of everything `read` returns, sorted.
    async fn entry_paths(folder: &Folder) -> Vec<String> {
        let entries = folder.read().await.unwrap().into_vec().await.unwrap();
        let mut paths: Vec<_> = entries
            .iter()
            .map(|entry| match entry {
                ReadEntry::Folder(folder) => folder.path(),
                ReadEntry::Document(doc) => doc.path(),
            })
            .map(|path| path.to_str().unwrap().replace('\\', "/"))
            .collect();
        paths.sort();
        paths
    }

    /// The paths of all documents `read_recursive` returns, sorted.
    async fn document_paths(folder: &Folder) -> Vec<String> {
        let read = folder.read_recursive().await.unwrap();
        let docs = read.into_vec().await.unwrap();
        let mut paths: Vec<_> = docs
            .iter()
            .map(|doc| doc.path().to_str().unwrap().replace('\\', "/"))
            .collect();
        paths.sort();
        paths
    }

    #[tokio::test]
    async fn listing_skips_config() {
        let dir = TempTree::new(fs_tree! {
            COLLECTION_CONFIG_DIR => {
                "collection.yaml" => "created: 2024-01-01T00:00:00Z\nlast_modified: 2024-01-01T00:00:00Z\n",
            },
            "doc.md" => "hello",
        })
        .await
        .unwrap();
        let root = Collection::open(&dir).await.unwrap().root();
        assert_eq!(entry_paths(&root).await, ["doc.md"]);
        assert_eq!(document_paths(&root).await, ["doc.md"]);
    }

    #[tokio::test]
    async fn listing_skips_attachments_of_documents() {
        let dir = TempTree::new(fs_tree! {
            "note.md" => "---\nattachments: a_files\n---\nhello",
            "a_files" => {
                "image.png" => b"png",
            },
            "scan.pdf" => b"%PDF",
            "scan.md" => "---\nsidecar_for: pdf\ntext: sidecar\nattachments: z_files\n---\n",
            "z_files" => {
                "image.png" => b"png",
            },
            "child" => {
                "nested.md" => "hello",
            },
        })
        .await
        .unwrap();
        let root = Collection::open(&dir).await.unwrap().root();
        assert_eq!(entry_paths(&root).await, ["child", "note.md", "scan.pdf"]);
        assert_eq!(
            document_paths(&root).await,
            ["child/nested.md", "note.md", "scan.pdf"]
        );
    }

    #[tokio::test]
    async fn listing_skips_attachments_further_down() {
        let dir = TempTree::new(fs_tree! {
            "note.md" => "---\nattachments: attachments/note\n---\nhello",
            "attachments" => {
                "note" => {
                    "image.png" => b"png",
                },
                "own.md" => "hello",
            },
        })
        .await
        .unwrap();
        let root = Collection::open(&dir).await.unwrap().root();
        assert_eq!(
            document_paths(&root).await,
            ["attachments/own.md", "note.md"]
        );
    }

    #[tokio::test]
    async fn listing_includes_folders_that_only_look_like_attachments() {
        let dir = TempTree::new(fs_tree! {
            "note.md" => "hello",
            "note_files" => {
                "own.md" => "hello",
            },
            "attachments" => {
                "own.md" => "hello",
            },
        })
        .await
        .unwrap();
        let root = Collection::open(&dir).await.unwrap().root();
        assert_eq!(
            document_paths(&root).await,
            ["attachments/own.md", "note.md", "note_files/own.md"]
        );
    }

    #[tokio::test]
    async fn folder_open() {
        let mut dir = TempTree::new(fs_tree! {
            "child" => {
                "doc.md" => "foo",
            },
        })
        .await
        .unwrap();

        // Open path in transient collection
        let folder = Folder::open(&dir).await.unwrap();
        let collection_path = folder.collection().path();
        assert_eq!(folder.path(), "");
        assert_eq!(
            fs::canonicalize(collection_path).await.unwrap(),
            fs::canonicalize(&dir).await.unwrap()
        );

        // Open path as root of persistent collection
        dir.add(fs_tree! {
            COLLECTION_CONFIG_DIR => {},
        })
        .await
        .unwrap();
        let folder = Folder::open(&dir).await.unwrap();
        assert_eq!(folder.path(), "");
        assert_eq!(
            fs::canonicalize(collection_path).await.unwrap(),
            fs::canonicalize(&dir).await.unwrap()
        );

        // Open path as child of persistent collection
        let child_path = dir.join("child");
        let folder = Folder::open(&child_path).await.unwrap();
        assert_eq!(folder.path(), "child");
        let collection_path = folder.collection().path();
        assert_eq!(
            fs::canonicalize(collection_path).await.unwrap(),
            fs::canonicalize(&dir).await.unwrap()
        );
    }

    #[tokio::test]
    async fn folder_folder() {
        let dir = TempTree::new(fs_tree! {
            "child" => {
                "nested" => {
                    "doc.md" => "foo",
                },
            },
        })
        .await
        .unwrap();

        let folder = Folder::open(&dir).await.unwrap();
        let child = folder.folder("child").await.unwrap();
        assert_eq!(child.path(), "child");
        let child = folder.folder(dir.join("child")).await.unwrap();
        assert_eq!(child.path(), "child");
        let nested = child.folder("nested").await.unwrap();
        assert_eq!(nested.path(), "child/nested");
        let nested = child
            .folder(dir.join("child").join("nested"))
            .await
            .unwrap();
        assert_eq!(nested.path(), "child/nested");

        let root = folder.folder(".").await.unwrap();
        assert_eq!(root.path(), "");
        let root = folder.folder(&dir).await.unwrap();
        assert_eq!(root.path(), "");
    }

    #[tokio::test]
    async fn folder_document() {
        // Document without metadata
        let dir = TempTree::new(fs_tree! {
            "doc.md" => "foo",
        })
        .await
        .unwrap();

        let folder = Folder::open(&dir).await.unwrap();
        let doc = folder.document("doc.md").await.unwrap();
        assert_eq!(doc.path(), "doc.md");
        assert_eq!(doc.collection(), folder.collection());
        assert_eq!(
            doc.text().await.unwrap().export(&mut None).as_deref(),
            Some("foo")
        );
    }

    #[tokio::test]
    async fn folder_read() {
        let dir = TempTree::new(fs_tree! {
            "doc.md" => "foo",
            "child" => {
                "nested.md" => "nested",
            },
        })
        .await
        .unwrap();

        let folder = Folder::open(&dir).await.unwrap();
        let mut entries = folder.read().await.unwrap().into_vec().await.unwrap();
        assert_eq!(entries.len(), 2);

        // Order of entries is not guaranteed, so we need to sort them
        entries.sort_by_key(|entry| match entry {
            ReadEntry::Document(doc) => doc.path().to_owned(),
            ReadEntry::Folder(folder) => folder.path().to_owned(),
        });

        match &entries[0] {
            ReadEntry::Folder(folder) => {
                assert_eq!(folder.path(), "child");
                assert_eq!(folder.name(), "child");
            }
            _ => panic!("Expected folder"),
        }
        match &entries[1] {
            ReadEntry::Document(doc) => {
                assert_eq!(doc.path(), "doc.md");
                assert_eq!(
                    doc.text().await.unwrap().export(&mut None).as_deref(),
                    Some("foo")
                );
            }
            _ => panic!("Expected document"),
        }
    }

    #[tokio::test]
    async fn folder_read_recursive() {
        let dir = TempTree::new(fs_tree! {
            "doc.md" => "foo",
            "child" => {
                "nested.md" => "nested",
            },
        })
        .await
        .unwrap();
        let folder = Folder::open(&dir).await.unwrap();
        let mut docs = folder
            .read_recursive()
            .await
            .unwrap()
            .into_vec()
            .await
            .unwrap();
        assert_eq!(docs.len(), 2);

        // Order of entries is not guaranteed, so we need to sort them
        docs.sort_by_key(|doc| doc.path().to_owned());

        assert_eq!(docs[0].path(), "child/nested.md");
        assert_eq!(
            docs[0].text().await.unwrap().export(&mut None).as_deref(),
            Some("nested")
        );
        assert_eq!(docs[1].path(), "doc.md");
        assert_eq!(
            docs[1].text().await.unwrap().export(&mut None).as_deref(),
            Some("foo")
        );
    }
}
