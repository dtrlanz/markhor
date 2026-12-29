use mime::Mime;
use serde::{Deserialize, Serialize};
use serde_yaml_ng::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    ffi::OsStr,
    path::{Path, PathBuf},
    sync::{
        OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};
use tokio::fs::{self, OpenOptions};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tracing::{debug, error, info, instrument, warn};

use crate::{
    chunking::{Chunker, ChunkerError},
    extension::{Comp, Id},
    library::{
        AccessLibraryError, Collection, Folder, HashValue, ReadEntry, Tag,
        document::{
            cache::Cache,
            sidecar::SidecarMetadata,
            text::{TextData, part_unit},
        },
    },
    permissions::{Permission, Restricted, normalize, permission_by_name},
};

mod attachments;
mod cache;
pub mod chunks;
mod copy;
mod front_matter;
mod links;
mod relink;
mod sidecar;
pub mod text;
pub use copy::DocumentCopy;
pub use links::{Backlink, Backlinks};
pub use relink::{LinkChanges, LinkUpdate, ManualLink, ManualLinkReason};
pub use sidecar::TextLocation;
pub use text::{Part, PartBuf, SetPartsError, Text, TextMut};

#[derive(Debug, Clone)]
pub struct Document {
    /// Absolute path to the source file
    pub(crate) absolute_path: PathBuf,

    /// Collection owning this document
    collection: Collection,

    /// Loaded on first use, see [`Self::load_text`]
    text: tokio::sync::OnceCell<LoadedText>,

    /// Like `metadata`, must match the files on disk until the text is loaded. Code that modifies
    /// either has to load the text first.
    storage: Storage,
    metadata: DocumentMetadata,
    metadata_hash: OnceLock<HashValue>,
    cache: Cache,
}

/// Where the metadata of a document is stored, which also determines where its text is.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Storage {
    /// In the Markdown source file, before the text, if there is any metadata.
    FrontMatter,
    /// In a separate Markdown file.
    Sidecar { path: PathBuf, text: TextLocation },
    /// Nowhere, since the source is not Markdown and has no sidecar. The text is in the source file
    /// if that is a text file, and otherwise there is none.
    None,
}

/// How to move a document, see [`Document::move_to`]. All paths are absolute.
#[derive(Debug)]
struct MovePlan {
    new_path: PathBuf,
    new_storage: Storage,
    /// The new name of the attachments directory, if it changes. The metadata in the file has to be
    /// updated before the move is carried out.
    new_attachments: Option<String>,
    /// The old and new paths of all files and directories to rename.
    moves: Vec<(PathBuf, PathBuf)>,
}

/// The text of a document, together with what was on disk when it was last loaded or saved.
#[derive(Debug, Clone)]
struct LoadedText {
    current: TextData,
    saved: SavedState,
}

/// The state of a document when it was last loaded or saved, used to save only what has changed and
/// to detect changes made by others.
#[derive(Debug, Clone)]
struct SavedState {
    /// Hash of the text as we would write it, which can differ in form from `text_on_disk`.
    text: HashValue,
    /// Hash of the text in the file. If others change the file, this stays the same until we
    /// overwrite their text.
    text_on_disk: HashValue,
    metadata: DocumentMetadata,
}

/// What [`Document::save`] does if the text was changed both through the document and on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnTextConflict {
    /// Return [`AccessLibraryError::TextConflict`] without writing anything.
    Fail,
    /// Replace the text on disk. This does not extend to metadata, except for `doc_parts`, which
    /// describes the text.
    Overwrite,
}

/// Which changes to save, and how.
#[derive(Debug, Clone, Copy)]
struct Changes {
    text: bool,
    metadata: bool,
    on_text_conflict: OnTextConflict,
}

/// The new content of a file, prepared before anything is written.
struct FileUpdate<'a> {
    path: &'a Path,
    content: String,
    /// Whether the content differs from what is on disk.
    needed: bool,
}

impl FileUpdate<'_> {
    async fn write(&self) -> Result<(), std::io::Error> {
        if self.needed {
            fs::write(self.path, &self.content).await?;
        }
        Ok(())
    }
}

/// Errors that can occur when chunking a document's text.
#[derive(Debug, thiserror::Error)]
pub enum ChunkDocumentError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error(transparent)]
    Library(#[from] AccessLibraryError),

    #[error(transparent)]
    Chunker(#[from] ChunkerError),
}

/// Errors that can occur when reading a document's already-chunked text.
#[derive(Debug, thiserror::Error)]
pub enum GetChunkedTextError {
    #[error("cache for this chunker has not been loaded or initialized")]
    CacheNotLoaded,
    #[error("chunks are out of date with the document text")]
    CacheOutdated,
}

/// Contents of the source file for [`Document::create`].
#[derive(Debug)]
pub enum NewSource<'a> {
    /// An empty file, for text documents whose text is added afterwards.
    Empty,
    /// Contents given in memory.
    Bytes(&'a [u8]),
    /// A file to copy. It must exist, and it is left in place.
    CopyFrom(PathBuf),
}

impl<'a> NewSource<'a> {
    async fn write_to(self, file: &mut fs::File) -> std::io::Result<()> {
        match self {
            NewSource::Empty => Ok(()),
            NewSource::Bytes(data) => file.write_all(&data).await,
            NewSource::CopyFrom(from) => {
                let mut input = fs::File::open(from).await?;
                tokio::io::copy(&mut input, file).await.map(|_| ())
            }
        }
    }
}

impl Document {
    /// Returns the relative path to the document within its collection.
    pub fn path(&self) -> &Path {
        self.absolute_path
            .strip_prefix(&self.collection.path())
            .unwrap()
    }

    pub fn name(&self) -> &str {
        self.absolute_path
            .file_stem()
            .and_then(OsStr::to_str)
            .unwrap()
    }

    /// Returns the collection owning this document.
    pub fn collection(&self) -> &Collection {
        &self.collection
    }

    pub fn tags(&self) -> impl Iterator<Item = &Tag> {
        // TODO
        std::iter::empty()
    }

    /// Returns the text, loading it on first use.
    ///
    /// # Errors
    ///
    /// Returns an error if the text cannot be read, or [`AccessLibraryError::ChangedOnDisk`] if the
    /// metadata has changed since the document was opened. The latter can be resolved by opening
    /// the document again.
    pub async fn text(&self) -> Result<Text<'_>, AccessLibraryError> {
        let text = self.text.get_or_try_init(|| self.load_text()).await?;
        Ok(text.current.view())
    }

    /// Returns the text for editing, loading it on first use. Fails like [`Self::text`].
    pub async fn text_mut(&mut self) -> Result<TextMut<'_>, AccessLibraryError> {
        self.text().await?;
        let text = self.text.get_mut().expect("text was just loaded");
        Ok(text.current.view_mut())
    }

    /// Chunks the document text with `chunker` and returns the text with access to its chunks.
    pub async fn chunked_text(
        &mut self,
        chunker: &Comp<dyn Chunker>,
    ) -> Result<Text<'_, &mut cache::ChunkCache>, ChunkDocumentError> {
        let text = self.text.get_or_try_init(|| self.load_text()).await?;
        let chunk_cache = self.cache.chunks(chunker.into()).await?;
        Ok(text.current.view().with_chunks(chunk_cache, chunker)?)
    }

    /// Returns the text with read-only access to chunks previously created by [`Self::chunked_text`]
    /// for `chunker`. Unlike `chunked_text`, this never chunks or loads anything.
    pub(crate) fn loaded_text(
        &self,
        chunker: &Id<dyn Chunker>,
    ) -> Result<Text<'_, &cache::ChunkCache>, GetChunkedTextError> {
        // Chunks can only be loaded after the text, so unloaded text means unloaded chunks.
        let text = self
            .text
            .get()
            .ok_or(GetChunkedTextError::CacheNotLoaded)?
            .current
            .view();
        let chunk_cache = self
            .cache
            .loaded_chunks(chunker)
            .ok_or(GetChunkedTextError::CacheNotLoaded)?;
        text.with_loaded_chunks(chunk_cache)
            .ok_or(GetChunkedTextError::CacheOutdated)
    }

    /// The metadata stored for this document. Fields that are not stored are `None`. See
    /// [`Self::mime`] and [`Restricted::permissions_required`] for the values that apply.
    pub fn metadata(&self) -> &DocumentMetadata {
        &self.metadata
    }

    /// The media type of the source file, inferred from its name unless stored in the metadata.
    pub fn mime(&self) -> Mime {
        self.metadata
            .mime
            .clone()
            .unwrap_or_else(|| infer_mime(&self.absolute_path))
    }

    /// The metadata as written to disk, in the form appropriate for `storage`. Empty if there is
    /// nothing to store.
    fn metadata_block(&self, storage: &Storage) -> Result<String, serde_yaml_ng::Error> {
        let yaml = match storage {
            Storage::Sidecar { text, .. } => serde_yaml_ng::to_string(&SidecarMetadata::new(
                &self.absolute_path,
                *text,
                &self.metadata,
            ))?,
            Storage::FrontMatter | Storage::None => {
                if self.metadata == DocumentMetadata::default() {
                    return Ok(String::new());
                }
                serde_yaml_ng::to_string(&self.metadata)?
            }
        };
        Ok(format!("---\n{}---\n", yaml))
    }

    pub async fn doc_hash(&self) -> Result<HashValue, AccessLibraryError> {
        let md_hash = self.metadata_hash.get_or_init(|| {
            let mut hasher = Sha256::new();
            hasher.update(serde_yaml_ng::to_string(&self.metadata).unwrap());
            // Path is included because it affects which scopes the document belongs in the same
            // way that metadata tags do.
            hasher.update(self.absolute_path.as_os_str().as_encoded_bytes());
            HashValue {
                value: hasher.finalize(),
            }
        });
        Ok(self.text().await?.hash() ^ *md_hash)
    }

    /// Creates a new document, writing its source file to `path`.
    ///
    /// `path` is where the new source file goes. It may be relative to the current directory. Its
    /// parent directory must exist, and the file itself must not.
    ///
    /// `source` supplies the file contents. Text documents may use [`NewSource::Empty`] and add
    /// text afterwards with [`Document::text_mut`] and [`Document::save`]. Binary documents need
    /// [`NewSource::Bytes`] or [`NewSource::CopyFrom`].
    ///
    /// Markdown keeps its metadata in the source file. Other sources keep it in a sidecar next to
    /// the source, see [`Self::create_sidecar`]. Text documents only get one if there is something to
    /// store. The returned document's `absolute_path` is the canonical form of `path`.
    ///
    /// With `None` for `required_permissions`, none are stored, so the collection default applies.
    /// If the source is Markdown that specifies permissions itself, those are kept.
    pub(crate) async fn create<'a>(
        collection: Collection,
        path: &Path,
        source: NewSource<'a>,
        required_permissions: Option<&[Permission]>,
    ) -> Result<Self, AccessLibraryError> {
        let parent = path
            .parent()
            .ok_or_else(|| AccessLibraryError::DirectoryNotFound(path.to_path_buf()))?;
        let parent = fs::canonicalize(parent).await.map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                AccessLibraryError::DirectoryNotFound(parent.to_path_buf())
            } else {
                AccessLibraryError::Io(e)
            }
        })?;
        let file_name = path.file_name().ok_or_else(|| {
            AccessLibraryError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "path has no file name",
            ))
        })?;
        let absolute_path = parent.join(file_name);
        if !absolute_path.starts_with(collection.path()) {
            return Err(AccessLibraryError::NotInCollection(absolute_path));
        }

        if matches!(source, NewSource::Empty) && !is_text(&infer_mime(&absolute_path)) {
            return Err(AccessLibraryError::SourceRequired(absolute_path));
        }
        if let NewSource::CopyFrom(from) = &source
            && !fs::try_exists(from).await?
        {
            return Err(AccessLibraryError::FileNotFound(from.clone()));
        }
        // Check this before writing anything
        if !is_markdown(&absolute_path) {
            sidecar::available_path(&absolute_path).await?;
        }

        // `create_new` fails if the file exists. Errors from here on are not cleaned up, since
        // the file would then belong to someone else.
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&absolute_path)
            .await
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::AlreadyExists {
                    AccessLibraryError::FileAlreadyExists(absolute_path.clone())
                } else {
                    AccessLibraryError::Io(e)
                }
            })?;
        let written = source.write_to(&mut file).await;
        drop(file);

        let result = match written {
            Ok(()) => Self::finish_create(collection, &absolute_path, required_permissions).await,
            Err(e) => Err(e.into()),
        };
        if result.is_err() {
            // Remove only what this call created. Storing the metadata comes last, and it leaves no
            // sidecar behind if it fails.
            let _ = fs::remove_file(&absolute_path).await;
        }
        result
    }

    /// Opens a newly written source file and stores the document's metadata.
    async fn finish_create(
        collection: Collection,
        absolute_path: &Path,
        required_permissions: Option<&[Permission]>,
    ) -> Result<Self, AccessLibraryError> {
        let mut doc = Self::open(collection, absolute_path).await?;
        doc.text().await?;
        if let Some(permissions) = required_permissions {
            doc.metadata.required_permissions = Some(normalize(permissions));
        }
        if is_markdown(absolute_path) {
            doc.save(OnTextConflict::Fail).await?;
        } else if !is_text(&doc.mime()) {
            // Needed in any case, since there is no other place for text
            doc.create_sidecar(TextLocation::Sidecar).await?;
        } else if doc.metadata != DocumentMetadata::default() {
            doc.create_sidecar(TextLocation::Source).await?;
        }
        Ok(doc)
    }

    /// Gives the document a sidecar, a separate Markdown file that stores its metadata.
    ///
    /// The sidecar of `foo.pdf` is `foo.md`, or `foo.pdf.md` if that name is taken. The name does
    /// not change afterwards. With [`TextLocation::Sidecar`], the text is stored in the sidecar from
    /// then on, and the source file is never modified.
    ///
    /// # Errors
    ///
    /// Returns an error if the document has a sidecar already, if both names are taken, or if the
    /// source is Markdown, which stores its own metadata. [`TextLocation::Source`] is an error
    /// unless the source is a text file.
    pub async fn create_sidecar(&mut self, text: TextLocation) -> Result<(), AccessLibraryError> {
        if is_markdown(&self.absolute_path) {
            return Err(AccessLibraryError::SidecarNotSupported(
                self.absolute_path.clone(),
                "Markdown files store their own metadata",
            ));
        }
        if text == TextLocation::Source && !is_text(&self.mime()) {
            return Err(AccessLibraryError::SidecarNotSupported(
                self.absolute_path.clone(),
                "text cannot be stored in a binary source file",
            ));
        }
        if let Storage::Sidecar { path, .. } = &self.storage {
            return Err(AccessLibraryError::FileAlreadyExists(path.clone()));
        }

        let text_export = self.export_text().await?;
        let path = sidecar::available_path(&self.absolute_path).await?;
        let storage = Storage::Sidecar {
            path: path.clone(),
            text,
        };
        let mut content = self.metadata_block(&storage)?;
        let (text_hash, text_on_disk) = match text {
            TextLocation::Sidecar => {
                let text = text_export.unwrap_or_default();
                content.push_str(&text);
                let on_disk = HashValue::from(front_matter::split(&content).1);
                (HashValue::from(&text), on_disk)
            }
            // The source file is not written here, so changes to the text remain unsaved
            TextLocation::Source => (self.saved().text, self.saved().text_on_disk),
        };
        write_new_file(&path, content.as_bytes()).await?;
        self.storage = storage;
        self.set_saved(text_hash, text_on_disk);
        Ok(())
    }

    /// Returns the text as it is stored on disk and updates `doc_parts` accordingly.
    async fn export_text(&mut self) -> Result<Option<String>, AccessLibraryError> {
        let mut doc_parts = self.metadata.doc_parts.clone();
        let export = self.text().await?.export(&mut doc_parts);
        self.metadata.doc_parts = doc_parts;
        Ok(export)
    }

    /// What is on disk, as far as we know. The text must have been loaded.
    fn saved(&self) -> &SavedState {
        let text = self.text.get().expect("text should have been loaded");
        &text.saved
    }

    /// Records that the current metadata and the text with the given hashes are on disk. The text
    /// must have been loaded.
    fn set_saved(&mut self, text: HashValue, text_on_disk: HashValue) {
        let saved = SavedState {
            text,
            text_on_disk,
            metadata: self.metadata.clone(),
        };
        let text = self.text.get_mut().expect("text should have been loaded");
        text.saved = saved;
    }

    /// Opens an existing document. Only its metadata is read; the text is loaded on first use.
    pub(crate) async fn open(
        collection: Collection,
        absolute_path: &Path,
    ) -> Result<Self, AccessLibraryError> {
        // Check if path exists and all that
        let absolute_path = fs::canonicalize(&absolute_path).await.map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                AccessLibraryError::FileNotFound(absolute_path.to_path_buf())
            } else {
                AccessLibraryError::Io(e)
            }
        })?;
        // Check if path is inside of collection
        if !absolute_path.starts_with(&collection.path()) {
            return Err(AccessLibraryError::NotInCollection(absolute_path));
        }

        let (metadata, storage) = resolve_metadata(&absolute_path).await?;
        let cache = Cache::new(&absolute_path, &collection).await;

        Ok(Document {
            absolute_path,
            collection,
            text: Default::default(),
            storage,
            metadata,
            metadata_hash: Default::default(),
            cache,
        })
    }

    /// Reads the text from disk.
    ///
    /// Fails if the metadata is no longer what it was when the document was opened. Otherwise, text
    /// that has become restricted since then could be accessed under the old permissions.
    #[instrument(skip(self), level = "debug", err)]
    async fn load_text(&self) -> Result<LoadedText, AccessLibraryError> {
        let content = match &self.storage {
            Storage::Sidecar {
                path,
                text: TextLocation::Sidecar,
            } => read_markdown_text(path).await?,
            Storage::Sidecar {
                text: TextLocation::Source,
                ..
            } => fs::read_to_string(&self.absolute_path).await?,
            Storage::FrontMatter => read_markdown_text(&self.absolute_path).await?,
            Storage::None if is_text(&self.mime()) => {
                fs::read_to_string(&self.absolute_path).await?
            }
            Storage::None => String::new(),
        };
        let text_on_disk = HashValue::from(&content);
        // An empty file has no text parts, so that any part can be added to it
        let content = Some(content).filter(|text| !text.is_empty());

        // Check the metadata after reading the text, not before. This way, if permissions are
        // tightened before restricted text is written, that text is never returned.
        let (metadata, storage) = resolve_metadata(&self.absolute_path).await?;
        if metadata != self.metadata || storage != self.storage {
            return Err(AccessLibraryError::ChangedOnDisk(
                self.absolute_path.clone(),
            ));
        }

        let mut current = TextData::new();
        current.import(content.as_deref(), self.metadata.doc_parts.as_deref());
        let saved = SavedState {
            // Exporting it now would give the same text
            text: text_on_disk,
            text_on_disk,
            metadata: self.metadata.clone(),
        };
        Ok(LoadedText { current, saved })
    }

    /// Writes changes to disk.
    ///
    /// Files are left alone unless the text or metadata they hold has been changed through this
    /// document. If only one of the two has, the other is kept as it is on disk. This includes any
    /// front matter that is not ours.
    ///
    /// # Errors
    ///
    /// Nothing is written if others have changed the same thing on disk since it was loaded:
    /// - If the text was changed on both sides, `on_text_conflict` decides whether this is an error.
    /// - If the same metadata field was, this always returns
    ///   [`AccessLibraryError::MetadataConflict`]. Agreeing to overwrite text must not, for example,
    ///   undo a restriction. To resolve the conflict, open the document again.
    ///
    /// Changes made while this method is running may go unnoticed.
    #[instrument(skip(self), fields(doc_path = %self.path().display()), err)]
    pub async fn save(
        &mut self,
        on_text_conflict: OnTextConflict,
    ) -> Result<(), AccessLibraryError> {
        info!("Saving document {:?}", self.absolute_path);
        // Text that was never accessed is loaded here. This must happen before anything is written,
        // so that a failure cannot overwrite the stored text.
        let text = self.export_text().await?.unwrap_or_default();
        let text_hash = HashValue::from(&text);
        self.create_sidecar_if_needed(&text, on_text_conflict)
            .await?;
        let saved = self.saved();
        let changes = Changes {
            text: saved.text != text_hash,
            metadata: saved.metadata != self.metadata,
            on_text_conflict,
        };

        if changes.text || changes.metadata {
            let text_on_disk = self.save_changes(&text, changes).await?;
            self.set_saved(text_hash, text_on_disk);
        }
        self.cache.save().await?;
        Ok(())
    }

    /// Creates a sidecar if there is something to save that has no other place. `text` is what will
    /// be saved.
    async fn create_sidecar_if_needed(
        &mut self,
        text: &str,
        on_text_conflict: OnTextConflict,
    ) -> Result<(), AccessLibraryError> {
        if self.storage != Storage::None || self.metadata.required_permissions.is_some() {
            // Permissions are checked when saving
            return Ok(());
        }
        let is_text = is_text(&self.mime());
        let saved = self.saved();
        let text_changed = saved.text != HashValue::from(text);
        let metadata_changed = saved.metadata != self.metadata;
        let has_metadata = metadata_changed && self.metadata != DocumentMetadata::default();
        if !has_metadata && (is_text || !text_changed) {
            return Ok(());
        }
        let location = if is_text {
            if text_changed {
                // Do not leave a sidecar behind if there is a conflict
                let changes = Changes {
                    text: text_changed,
                    metadata: metadata_changed,
                    on_text_conflict,
                };
                self.update_source(text, changes).await?;
            }
            TextLocation::Source
        } else {
            TextLocation::Sidecar
        };
        self.create_sidecar(location).await
    }

    /// Returns the new value of [`SavedState::text_on_disk`].
    async fn save_changes(
        &self,
        text: &str,
        changes: Changes,
    ) -> Result<HashValue, AccessLibraryError> {
        let mut text_on_disk = self.saved().text_on_disk;
        match &self.storage {
            Storage::FrontMatter
            | Storage::Sidecar {
                text: TextLocation::Sidecar,
                ..
            } => {
                let path = match &self.storage {
                    Storage::Sidecar { path, .. } => path,
                    _ => &self.absolute_path,
                };
                debug!("Saving {:?} in {:?}", self.absolute_path, path);
                let exists = fs::try_exists(path).await?;
                let update = self.update_markdown(path, Some(text), changes).await?;
                update.write().await?;
                // If the file was gone, its text has been written again
                if changes.text || !exists {
                    text_on_disk = HashValue::from(front_matter::split(&update.content).1);
                }
            }
            Storage::Sidecar {
                path,
                text: TextLocation::Source,
            } => {
                debug!("Saving {:?} with sidecar {:?}", self.absolute_path, path);
                // Prepare both before writing either. Any text in the sidecar is not ours, so it is
                // never changed.
                let sidecar = self.update_markdown(path, None, changes).await?;
                if changes.text {
                    let source = self.update_source(text, changes).await?;
                    source.write().await?;
                    text_on_disk = HashValue::from(text);
                }
                sidecar.write().await?;
            }
            Storage::None => {
                if self.metadata.required_permissions.is_some() {
                    // The collection default would apply the next time the document is opened. Fail
                    // before anything is written.
                    return Err(AccessLibraryError::PermissionsNotStorable(
                        self.absolute_path.clone(),
                    ));
                }
                // For anything else, `create_sidecar_if_needed` has created a sidecar
                if changes.text && is_text(&self.mime()) {
                    let source = self.update_source(text, changes).await?;
                    source.write().await?;
                    text_on_disk = HashValue::from(text);
                }
            }
        }
        Ok(text_on_disk)
    }

    /// Prepares writing `text` to the source file, which must not be Markdown.
    async fn update_source(
        &self,
        text: &str,
        changes: Changes,
    ) -> Result<FileUpdate<'_>, AccessLibraryError> {
        if changes.on_text_conflict == OnTextConflict::Fail
            && let Some(current) = read_if_exists(&self.absolute_path).await?
        {
            self.check_text_conflict(&self.absolute_path, &current, text)?;
        }
        Ok(FileUpdate {
            path: &self.absolute_path,
            content: text.to_string(),
            needed: true,
        })
    }

    /// Prepares an update of the Markdown file at `path`, which is either the source file or the
    /// sidecar. Pass `None` for `text` if the document's text is not stored there.
    async fn update_markdown<'a>(
        &self,
        path: &'a Path,
        text: Option<&str>,
        changes: Changes,
    ) -> Result<FileUpdate<'a>, AccessLibraryError> {
        let Some(current) = read_if_exists(path).await? else {
            // The file is gone, so write everything
            return Ok(FileUpdate {
                path,
                content: join_block(
                    self.metadata_block(&self.storage)?,
                    text.unwrap_or_default(),
                ),
                needed: true,
            });
        };
        if path != self.absolute_path && !sidecar::belongs_to(path, &self.absolute_path).await? {
            // Someone has put another file in its place
            return Err(AccessLibraryError::ChangedOnDisk(path.to_path_buf()));
        }
        let (block, current_text) = front_matter::split(&current);
        let metadata = front_matter::parse(block);

        if path == self.absolute_path
            && let Ok(metadata) = &metadata
            && let Some(source_path) = sidecar::declared_source(path, metadata)?
        {
            return Err(AccessLibraryError::IsSidecar {
                path: path.to_path_buf(),
                source_path,
            });
        }

        let new_text = text.filter(|_| changes.text);
        let fields = match metadata {
            Ok(metadata) => {
                let on_disk = DocumentMetadata::from_yaml(metadata, path)?;
                if new_text.is_some() && changes.on_text_conflict == OnTextConflict::Fail {
                    // How the text is divided into parts belongs to the text
                    let on_disk = part_unit(on_disk.doc_parts.as_deref());
                    let saved = part_unit(self.saved().metadata.doc_parts.as_deref());
                    if on_disk != saved && on_disk != part_unit(self.metadata.doc_parts.as_deref())
                    {
                        return Err(AccessLibraryError::TextConflict(path.to_path_buf()));
                    }
                }
                self.fields_to_save(&on_disk, path, new_text.is_some())?
            }
            Err(_) if changes.metadata => {
                return Err(AccessLibraryError::InvalidMetadata {
                    path: path.to_path_buf(),
                    reason: "cannot add to front matter that is not valid".into(),
                });
            }
            Err(_) => Vec::new(),
        };
        let new_block = if fields.is_empty() {
            block.to_string()
        } else {
            front_matter::update(block, &fields).ok_or_else(|| {
                AccessLibraryError::InvalidMetadata {
                    path: path.to_path_buf(),
                    reason: "cannot add to front matter that is not a mapping".into(),
                }
            })?
        };

        let content = match new_text {
            Some(text) => join_block(new_block, text),
            None if new_block == block => current.clone(),
            None => join_block(new_block, current_text),
        };

        if new_text.is_some() && changes.on_text_conflict == OnTextConflict::Fail {
            // Compare with the text as it would be read back
            self.check_text_conflict(path, current_text, front_matter::split(&content).1)?;
        }
        Ok(FileUpdate {
            path,
            needed: content != current,
            content,
        })
    }

    /// Fails if replacing the `current` text in the file at `path` would undo someone's changes.
    fn check_text_conflict(
        &self,
        path: &Path,
        current: &str,
        new: &str,
    ) -> Result<(), AccessLibraryError> {
        if current != new && HashValue::from(current) != self.saved().text_on_disk {
            return Err(AccessLibraryError::TextConflict(path.to_path_buf()));
        }
        Ok(())
    }

    /// Returns the metadata fields that have to be written, with their current values. `on_disk` is
    /// what the file at `path` holds now.
    ///
    /// Fails if any of the fields was changed on disk since the document was loaded or saved.
    fn fields_to_save(
        &self,
        on_disk: &DocumentMetadata,
        path: &Path,
        text_is_written: bool,
    ) -> Result<Vec<(Value, Option<Value>)>, AccessLibraryError> {
        let to_mapping = |metadata: &DocumentMetadata| {
            serde_yaml_ng::to_value(metadata)
                .map(|value| value.as_mapping().cloned().unwrap_or_default())
        };
        let new = to_mapping(&self.metadata)?;
        let saved = to_mapping(&self.saved().metadata)?;
        let current = to_mapping(on_disk)?;

        let removed = saved.keys().filter(|key| !new.contains_key(*key));
        let mut fields = Vec::new();
        for key in removed.chain(new.keys()) {
            let value = new.get(key);
            if key.as_str() == Some("doc_parts") {
                // Handled below
                continue;
            }
            if value == saved.get(key) {
                continue;
            }
            if current.get(key) != saved.get(key) && current.get(key) != value {
                return Err(AccessLibraryError::MetadataConflict {
                    path: path.to_path_buf(),
                    field: match key.as_str() {
                        Some(name) => name.to_string(),
                        None => serde_yaml_ng::to_string(key)?.trim_end().to_string(),
                    },
                });
            }
            fields.push((key.clone(), value.cloned()));
        }
        // `doc_parts` belongs to the text, so it has to match the text that will be in the file.
        // Different values can mean the same.
        let unit = |metadata: &DocumentMetadata| {
            part_unit(metadata.doc_parts.as_deref()).map(str::to_string)
        };
        let doc_parts_changed = unit(&self.metadata) != unit(&self.saved().metadata);
        if (text_is_written || doc_parts_changed) && unit(&self.metadata) != unit(on_disk) {
            fields.insert(0, ("doc_parts".into(), new.get("doc_parts").cloned()));
        }
        Ok(fields)
    }

    /// Absolute path to the file holding the metadata of this document, if that is not the source
    /// file itself.
    fn sidecar_path(&self) -> Option<&Path> {
        match &self.storage {
            Storage::Sidecar { path, .. } => Some(path),
            Storage::FrontMatter | Storage::None => None,
        }
    }

    /// Absolute path to the directory holding the attachments of this document, if it has any.
    pub(super) fn attachments_dir(&self) -> Option<PathBuf> {
        let dir = self.metadata.attachments.as_deref()?;
        Some(attachments::absolute_dir(&self.absolute_path, dir))
    }

    /// Writes `data` as an attachment of this document. Returns the attachment's path relative to
    /// the directory containing the document.
    ///
    /// The first attachment creates a directory next to the document and records it in the metadata,
    /// so the document has to be saved afterwards. A document that has no place for metadata is given
    /// a sidecar.
    ///
    /// # Errors
    ///
    /// Returns an error if `name` is not a plain file name, if there is an attachment with that name
    /// already, or if both names the directory could have are taken. An existing attachment is never
    /// overwritten, since copies of a document share a directory.
    pub async fn write_attachment(
        &mut self,
        name: &str,
        data: &[u8],
    ) -> Result<PathBuf, AccessLibraryError> {
        if !attachments::is_valid_name(name) {
            return Err(AccessLibraryError::InvalidAttachmentName(name.to_string()));
        }
        let attachments_dir = match self.attachments_dir() {
            Some(dir) => {
                fs::create_dir_all(&dir).await?;
                dir
            }
            None => {
                // The text must be loaded before the metadata is changed
                self.text().await?;
                if self.storage == Storage::None {
                    let text = if is_text(&self.mime()) {
                        TextLocation::Source
                    } else {
                        TextLocation::Sidecar
                    };
                    self.create_sidecar(text).await?;
                }
                let dir = attachments::create_dir(&self.absolute_path).await?;
                let absolute_dir = attachments::absolute_dir(&self.absolute_path, &dir);
                self.metadata.attachments = Some(dir);
                absolute_dir
            }
        };
        let path = attachments_dir.join(name);
        write_new_file(&path, data).await?;
        let parent = self.absolute_path.parent().unwrap();
        Ok(path.strip_prefix(parent).unwrap().to_path_buf())
    }

    /// Moves or renames the document, so that its path becomes `path`.
    ///
    /// Like [`Self::path`], `path` is relative to the collection, not to the document's current
    /// folder. It includes the file name, whose extension must stay the same. The folder must exist.
    ///
    /// This takes along the sidecar, the attachments directory and the cache. The directory keeps its
    /// name, so links to the attachments stay valid. Other relative links, in this document or to it,
    /// are not updated, see [`Self::move_and_update_links`]. Unsaved changes stay unsaved.
    ///
    /// # Errors
    ///
    /// Returns an error if `path` is outside of the collection, if any of the names is taken at the
    /// destination, or if another document uses the same attachments directory and that would have to
    /// move. In case of an error, the document stays where it was.
    #[instrument(skip(self, path), fields(from = %self.path().display(), to = %path.as_ref().display()), err(level = "debug"))]
    pub async fn move_to(&mut self, path: impl AsRef<Path>) -> Result<(), AccessLibraryError> {
        let plan = self.plan_move(path.as_ref(), false).await?;
        self.carry_out(plan).await
    }

    /// Checks whether the document can be moved to `path`, and what this involves. If
    /// `rename_attachments`, their directory is renamed if it is named after the document. This
    /// requires updating the metadata and links.
    async fn plan_move(
        &self,
        path: &Path,
        rename_attachments: bool,
    ) -> Result<MovePlan, AccessLibraryError> {
        let old_path = self.absolute_path.clone();
        let (new_path, new_storage, mut moves) = self.plan_files(path).await?;
        let mut new_attachments = None;
        if let Some(dir) = &self.metadata.attachments {
            let old_dir = attachments::absolute_dir(&old_path, dir);
            if rename_attachments {
                new_attachments = attachments::new_name(dir, &old_path, &new_path).await?;
            }
            let is_same_folder = old_path.parent() == new_path.parent();
            let has_to_move = !is_same_folder || new_attachments.is_some();
            if !has_to_move {
                new_attachments = None;
            } else if !fs::try_exists(&old_dir).await? {
                new_attachments = None;
                // The document would claim a directory that is not its own
                let new_dir = attachments::absolute_dir(&new_path, dir);
                if !is_same_folder && fs::try_exists(&new_dir).await? {
                    return Err(AccessLibraryError::FileAlreadyExists(new_dir));
                }
            } else {
                match self.check_attachments_not_shared(&old_dir).await {
                    Ok(()) => {
                        let new_dir = new_attachments.as_ref().unwrap_or(dir);
                        moves.push((old_dir, attachments::absolute_dir(&new_path, new_dir)));
                    }
                    // It can stay where it is
                    Err(AccessLibraryError::AttachmentsShared { .. }) if is_same_folder => {
                        new_attachments = None;
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        for (from, to) in &moves {
            if fs::try_exists(to).await? && !is_case_change(from, to).await {
                return Err(AccessLibraryError::FileAlreadyExists(to.clone()));
            }
        }

        Ok(MovePlan {
            new_path,
            new_storage,
            new_attachments,
            moves,
        })
    }

    /// Checks whether the document could be at `path`, apart from whether files exist there already.
    /// Returns the absolute path, the storage, and the old and new paths of the source file and the
    /// sidecar, in this order.
    async fn plan_files(
        &self,
        path: &Path,
    ) -> Result<(PathBuf, Storage, Vec<(PathBuf, PathBuf)>), AccessLibraryError> {
        let old_path = self.absolute_path.clone();
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return Err(AccessLibraryError::InvalidDocumentName(path.to_path_buf()));
        };
        if !name.to_str().is_some_and(attachments::is_file_name) {
            return Err(AccessLibraryError::InvalidDocumentName(path.to_path_buf()));
        }
        let folder = self.collection.folder(parent).await?;
        let new_path = self.collection.path().join(folder.path()).join(name);
        let extension = |path: &Path| path.extension().map(OsStr::to_ascii_lowercase);
        if extension(&old_path) != extension(&new_path) {
            return Err(AccessLibraryError::ExtensionChanged {
                from: old_path,
                to: new_path,
            });
        }

        // Go by what is on disk, since that is what will be moved
        let (metadata, storage) = resolve_metadata(&old_path).await?;
        if storage != self.storage || metadata.attachments != self.metadata.attachments {
            return Err(AccessLibraryError::ChangedOnDisk(old_path));
        }

        let mut moves = vec![(old_path.clone(), new_path.clone())];
        let new_storage = match &self.storage {
            Storage::Sidecar { path, text } => {
                let new_sidecar = if is_case_change(&old_path, &new_path).await {
                    sidecar::corresponding_path(path, &old_path, &new_path)
                } else {
                    sidecar::available_path(&new_path).await?
                };
                if new_sidecar != *path {
                    moves.push((path.clone(), new_sidecar.clone()));
                }
                Storage::Sidecar {
                    path: new_sidecar,
                    text: *text,
                }
            }
            Storage::None => {
                if let Some(orphan) = sidecar::find(&new_path).await? {
                    // The document would take on its metadata
                    return Err(AccessLibraryError::FileAlreadyExists(orphan.path));
                }
                Storage::None
            }
            Storage::FrontMatter => Storage::FrontMatter,
        };
        Ok((new_path, new_storage, moves))
    }

    async fn carry_out(&mut self, plan: MovePlan) -> Result<(), AccessLibraryError> {
        rename_all(&plan.moves).await?;
        self.absolute_path = plan.new_path;
        self.storage = plan.new_storage;
        if plan.new_attachments.is_some() {
            self.metadata.attachments = plan.new_attachments;
        }
        self.metadata_hash = OnceLock::new();
        self.cache
            .move_to(&self.absolute_path, &self.collection)
            .await;
        Ok(())
    }

    /// Fails if another document in the same folder or in a parent folder has attachments in `dir`,
    /// or might have, because it cannot be opened.
    async fn check_attachments_not_shared(&self, dir: &Path) -> Result<(), AccessLibraryError> {
        let root = self.collection.path();
        let folders = self.absolute_path.ancestors().skip(1);
        for path in folders.take_while(|path| path.starts_with(root)) {
            let mut entries = Folder::new(path.to_path_buf(), self.collection.clone())
                .read()
                .await?;
            // Documents come first
            while let Some(ReadEntry::Document(other)) = entries.next_entry().await? {
                if other.absolute_path != self.absolute_path
                    && other.attachments_dir().is_some_and(|d| d.starts_with(dir))
                {
                    return Err(AccessLibraryError::AttachmentsShared {
                        path: dir.to_path_buf(),
                        other: other.absolute_path,
                    });
                }
            }
            for other in entries.skipped() {
                if may_have_attachments_in(other, dir).await {
                    return Err(AccessLibraryError::AttachmentsShared {
                        path: dir.to_path_buf(),
                        other: other.clone(),
                    });
                }
            }
        }
        Ok(())
    }

    /// Removes the document, its sidecar, and the given attachments, as left by a failed
    /// import. The attachments directory is removed only when empty, so unrelated files are never
    /// deleted.
    ///
    /// `attachments` are paths relative to the directory containing the document, as returned by
    /// [`write_attachment`](Self::write_attachment).
    pub async fn discard(&self, attachments: &[PathBuf]) {
        let parent = self.absolute_path.parent().unwrap();
        for rel in attachments {
            let _ = fs::remove_file(parent.join(rel)).await;
        }
        if let Some(dir) = self.attachments_dir() {
            let _ = fs::remove_dir(dir).await;
        }
        self.remove_files().await;
    }

    /// Removes the source file and the document's own sidecar, if any.
    async fn remove_files(&self) {
        if let Storage::Sidecar { path, .. } = &self.storage
            && matches!(
                sidecar::belongs_to(path, &self.absolute_path).await,
                Ok(true)
            )
        {
            let _ = fs::remove_file(path).await;
        }
        let _ = fs::remove_file(&self.absolute_path).await;
    }
}

// TODO: A bit more thought should go into what exactly these permissions apply to. You'll want an
// agent to be able to search through documents in its scope and read at least some metadata before
// accessing the document content and thus incurring any restrictions attached to that document.
// But you could also leak sensitive information via metadata. We'll probably start with a fairly
// pragmatic approach that's explictly not watertight. Permissions could become more finegrained
// later on.
impl Restricted for Document {
    fn permissions_required(&self) -> &[Permission] {
        self.metadata
            .required_permissions
            .as_deref()
            .unwrap_or_else(|| self.collection.default_permissions())
    }
}

fn infer_mime(path: &Path) -> Mime {
    mime_guess2::from_path(path).first_or_octet_stream()
}

/// Whether files of this type are UTF-8 text.
fn is_text(mime: &Mime) -> bool {
    mime.type_() == mime::TEXT
        || mime.suffix() == Some(mime::JSON)
        || mime.suffix() == Some(mime::XML)
}

/// Whether the file at `path` is Markdown and therefore stores its own metadata.
///
/// This goes by the path, since the type declared in the metadata may be wrong and is only known
/// after deciding how to read the file.
fn is_markdown(path: &Path) -> bool {
    let mime = infer_mime(path);
    mime.type_() == mime::TEXT && mime.subtype() == "markdown"
}

/// Fails unless a document can be created at `path`, i.e., neither the file nor a sidecar for it
/// exists and there is a name available for a new sidecar if it needs one.
pub(super) async fn check_new_document(path: &Path) -> Result<(), AccessLibraryError> {
    if fs::try_exists(path).await? {
        return Err(AccessLibraryError::FileAlreadyExists(path.to_path_buf()));
    }
    if !is_markdown(path) {
        sidecar::available_path(path).await?;
    }
    Ok(())
}

/// Fails unless there is a name available for the attachments directory of a new document at `path`.
pub(super) async fn check_new_attachments(path: &Path) -> Result<(), AccessLibraryError> {
    attachments::check_available(path).await
}

/// Whether renaming `from` to `to` only changes the case of its name, in a file system where both
/// names mean the same file. In that case, `to` exists although nothing else has that name.
async fn is_case_change(from: &Path, to: &Path) -> bool {
    let lowercase = |path: &Path| path.to_string_lossy().to_lowercase();
    if from == to || lowercase(from) != lowercase(to) {
        return false;
    }
    if fs::symlink_metadata(to).await.is_ok_and(|m| m.is_symlink()) {
        return false;
    }
    match (fs::canonicalize(from).await, fs::canonicalize(to).await) {
        (Ok(from), Ok(to)) => from == to,
        _ => false,
    }
}

/// Renames files and directories, given as pairs of old and new paths. If one of them fails, undoes
/// those before it.
async fn rename_all(moves: &[(PathBuf, PathBuf)]) -> Result<(), std::io::Error> {
    for (idx, (from, to)) in moves.iter().enumerate() {
        let mut result = Ok(());
        if let Some(parent) = to.parent() {
            result = fs::create_dir_all(parent).await;
        }
        if result.is_ok() {
            result = fs::rename(from, to).await;
        }
        if let Err(e) = result {
            for (from, to) in moves[..idx].iter().rev() {
                if let Err(e) = fs::rename(to, from).await {
                    error!("Could not move {to:?} back to {from:?}: {e}");
                }
            }
            return Err(e);
        }
    }
    Ok(())
}

/// Whether the document at `path`, which cannot be opened, may have attachments in `dir`. If in
/// doubt, it does.
async fn may_have_attachments_in(path: &Path, dir: &Path) -> bool {
    let Some(name) = dir.file_name().map(|name| name.to_string_lossy()) else {
        return false;
    };
    let mut files = sidecar::candidates(path);
    if is_markdown(path) {
        files.push(path.to_path_buf());
    }
    for file in files {
        if fs::metadata(&file).await.is_ok_and(|m| m.is_dir()) {
            continue;
        }
        match fs::read(&file).await {
            Ok(content) if !String::from_utf8_lossy(&content).contains(&*name) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            _ => return true,
        }
    }
    false
}

/// Replaces the content of a file. If this fails, the file stays as it was.
async fn replace_file(path: &Path, content: &str) -> Result<(), std::io::Error> {
    static COUNT: AtomicU64 = AtomicU64::new(0);

    let path = fs::canonicalize(path).await?;
    // Files that are protected from writing could be replaced on some platforms
    drop(OpenOptions::new().write(true).open(&path).await?);
    let permissions = fs::metadata(&path).await?.permissions();
    let count = COUNT.fetch_add(1, Ordering::Relaxed);
    let new_file = path.with_file_name(format!(".markhor-{}-{count}.tmp", std::process::id()));
    let mut result = fs::write(&new_file, content).await;
    if result.is_ok() {
        result = fs::set_permissions(&new_file, permissions).await;
    }
    if result.is_ok() {
        result = fs::rename(&new_file, &path).await;
    }
    if result.is_err() {
        let _ = fs::remove_file(&new_file).await;
    }
    result
}

/// Joins a metadata block, which can be empty, with the text after it.
fn join_block(mut block: String, text: &str) -> String {
    if !block.is_empty() && !block.ends_with('\n') && !text.is_empty() {
        block.push('\n');
    }
    if block.trim().is_empty() && !front_matter::split(text).0.trim().is_empty() {
        // The start of the text would be taken for metadata
        block = "---\n{}\n---\n".to_string();
    }
    block + text
}

/// Writes a file that must not exist yet. Leaves nothing behind on failure.
async fn write_new_file(path: &Path, content: &[u8]) -> Result<(), AccessLibraryError> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .await
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                AccessLibraryError::FileAlreadyExists(path.to_path_buf())
            } else {
                AccessLibraryError::Io(e)
            }
        })?;
    let mut result = file.write_all(content).await;
    if result.is_ok() {
        result = file.flush().await;
    }
    drop(file);
    if result.is_err() {
        let _ = fs::remove_file(path).await;
    }
    Ok(result?)
}

/// Finds the metadata stored for the document at `path`, and where it is. The text is not read.
///
/// Markdown files may contain metadata. Other files may have a sidecar.
async fn resolve_metadata(path: &Path) -> Result<(DocumentMetadata, Storage), AccessLibraryError> {
    if is_markdown(path) {
        let metadata = match read_metadata_header(path).await? {
            Ok(value) => {
                if let Some(source_path) = sidecar::declared_source(path, &value)? {
                    return Err(AccessLibraryError::IsSidecar {
                        path: path.to_path_buf(),
                        source_path,
                    });
                }
                DocumentMetadata::from_yaml(value, path)?
            }
            // Not an error, since the front matter need not be ours. A typo in it should not make
            // the document inaccessible.
            Err(e) => {
                warn!(
                    "Ignoring invalid front matter in {:?}, including any permissions: {}",
                    path, e
                );
                DocumentMetadata::default()
            }
        };
        return Ok((metadata, Storage::FrontMatter));
    }
    if let Some(sidecar) = sidecar::find(path).await? {
        debug!("Found metadata of {:?} in {:?}", path, sidecar.path);
        let metadata = DocumentMetadata::from_yaml(sidecar.metadata, &sidecar.path)?;
        let storage = Storage::Sidecar {
            path: sidecar.path,
            text: sidecar.text,
        };
        return Ok((metadata, storage));
    }
    Ok((DocumentMetadata::default(), Storage::None))
}

async fn read_if_exists(path: &Path) -> Result<Option<String>, std::io::Error> {
    match fs::read_to_string(path).await {
        Ok(content) => Ok(Some(content)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Reads a Markdown file, leaving out its metadata block.
async fn read_markdown_text(path: &Path) -> Result<String, std::io::Error> {
    let content = fs::read_to_string(path).await?;
    Ok(front_matter::split(&content).1.to_string())
}

/// Reads the metadata block at the start of a Markdown file without reading the text after it.
/// Returns an empty mapping if there is no such block.
///
/// This only looks for the end of the block. The Markdown parser decides whether there is one, and
/// it is given the whole file if it finds none in the part read so far. Otherwise, a disagreement
/// between the two could cause the permissions in the block to be missed.
async fn read_metadata_header(
    path: &Path,
) -> Result<Result<Value, serde_yaml_ng::Error>, std::io::Error> {
    let mut reader = BufReader::new(fs::File::open(path).await?);
    let mut content = String::new();
    let mut in_block = false;
    loop {
        let line_start = content.len();
        if reader.read_line(&mut content).await? == 0 {
            // End of file
            return Ok(front_matter::parse(&content));
        }
        let line = &content[line_start..];

        if in_block {
            if front_matter::is_closing_fence(line) {
                break;
            }
        } else if front_matter::is_opening_fence(line) {
            in_block = true;
        } else if !line.trim().is_empty() {
            // The text starts here, so there is no metadata block.
            return Ok(front_matter::parse(&content));
        }
    }

    let metadata = front_matter::parse(&content);
    if !front_matter::is_present(&metadata) {
        reader.read_to_string(&mut content).await?;
        return Ok(front_matter::parse(&content));
    }
    Ok(metadata)
}

async fn write_markdown_file<T: Serialize + ?Sized>(
    path: &Path,
    text: &str,
    metadata: &T,
) -> Result<(), AccessLibraryError> {
    let metadata = serde_yaml_ng::to_string(metadata)?;
    let markdown = format!("---\n{}\n---\n{}", metadata, text);
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(path)
        .await?;
    file.write_all(markdown.as_bytes()).await?;
    Ok(())
}

/// Metadata as stored on disk. All fields are optional.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct DocumentMetadata {
    #[serde(
        serialize_with = "mime_serde::serialize",
        skip_serializing_if = "Option::is_none"
    )]
    pub mime: Option<Mime>,
    #[serde(skip_serializing_if = "Option::is_none")]
    /// If the text is divided into parts, this is the unit of the markers between them, such as
    /// `page` for `<milestone unit="page" n="1" />`. If empty, the unit is `part`.
    pub doc_parts: Option<String>,
    /// The directory holding the document's attachments, relative to the one containing the
    /// document. Always below it, with `/` as the separator.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attachments: Option<String>,
    /// If `None`, the collection default applies. An empty list means unrestricted.
    #[serde(
        serialize_with = "permission_names::serialize",
        skip_serializing_if = "Option::is_none"
    )]
    pub required_permissions: Option<Vec<Permission>>,
    #[serde(flatten)]
    other_fields: serde_yaml_ng::Mapping,
}

impl DocumentMetadata {
    /// Interprets YAML read from the file at `origin`.
    ///
    /// Invalid permissions are errors, never dropped, since dropping a restriction would make the
    /// document more accessible than intended. Other invalid values are ignored with a warning.
    /// They stay in the file unless they are replaced, since only changed fields are saved.
    fn from_yaml(value: Value, origin: &Path) -> Result<Self, AccessLibraryError> {
        let Value::Mapping(mut fields) = value else {
            // There are no fields, e.g., because there is only a comment
            return Ok(Self::default());
        };
        // Not `remove`, which would change the order of the other fields
        let mut take = |name| fields.shift_remove(name).unwrap_or_default();
        let ignore = |name: &str, error: &dyn std::fmt::Display| {
            warn!("Ignoring invalid `{name}` in {origin:?}: {error}");
        };

        let mime = serde_yaml_ng::from_value::<Option<String>>(take("mime"))
            .unwrap_or_else(|e| {
                ignore("mime", &e);
                None
            })
            .and_then(|mime| mime.parse().inspect_err(|e| ignore("mime", e)).ok());
        let doc_parts = serde_yaml_ng::from_value(take("doc_parts")).unwrap_or_else(|e| {
            ignore("doc_parts", &e);
            None
        });
        let attachments = serde_yaml_ng::from_value::<Option<String>>(take("attachments"))
            .unwrap_or_else(|e| {
                ignore("attachments", &e);
                None
            })
            .filter(|dir| {
                let is_valid = attachments::is_valid_dir(dir);
                if !is_valid {
                    ignore("attachments", &"not a directory below the document's own");
                }
                is_valid
            });
        let required_permissions =
            serde_yaml_ng::from_value::<Option<Vec<String>>>(take("required_permissions"))
                .map_err(|e| AccessLibraryError::InvalidMetadata {
                    path: origin.to_path_buf(),
                    reason: format!("required_permissions: {e}"),
                })?
                .map(|names| {
                    names
                        .into_iter()
                        .map(|name| {
                            permission_by_name(&name).ok_or_else(|| {
                                AccessLibraryError::UnknownPermission {
                                    name,
                                    path: origin.to_path_buf(),
                                }
                            })
                        })
                        .collect::<Result<Vec<_>, _>>()
                })
                .transpose()?;
        Ok(Self {
            mime,
            doc_parts,
            attachments,
            required_permissions,
            other_fields: fields,
        })
    }
}

mod mime_serde {
    use super::*;
    use serde::Serializer;

    pub fn serialize<S: Serializer>(mime: &Option<Mime>, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_some(&mime.as_ref().map(Mime::as_ref))
    }
}

/// Serde helpers for permission lists. Permissions are stored by name and resolved only here, so
/// `Permission` itself has no serde impls for other crates to depend on.
mod permission_names {
    use super::*;
    use serde::Serializer;

    pub fn serialize<S: Serializer>(
        permissions: &Option<Vec<Permission>>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(permissions.iter().flatten().map(Permission::name))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub(crate) struct ExtensionCache {
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    hash: Option<HashValue>,
    #[serde(default)]
    #[serde(skip_serializing_if = "Value::is_null")]
    data: serde_yaml_ng::Value,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extension::TryIntoComp;
    use crate::library::fs_test_utils::{TempTree, fs_tree};
    use crate::library::{CACHE_DIR, COLLECTION_CONFIG_DIR};
    use crate::markdown::{ToMarkdown, WITH_MILESTONES};
    use crate::permissions::{ON_DEVICE, PUBLIC};
    use crate::{chunking::test_chunker::FixedSizeChunkerExtension, embedding::Embedding};

    #[tokio::test]
    async fn document_open() {
        let metadata = DocumentMetadata {
            required_permissions: Some(vec![]),
            ..Default::default()
        };
        let metadata_str = serde_yaml_ng::to_string(&metadata).unwrap();

        let dir = TempTree::new(fs_tree! {
            "doc.md" => "foo",
            "doc2.md" => { format!("---\n{}---\nfoo", &metadata_str) },
        })
        .await
        .unwrap();
        let collection = Collection::open(&dir).await.unwrap();

        // Document without metadata
        let doc = Document::open(collection.clone(), &dir.join("doc.md"))
            .await
            .unwrap();
        assert_eq!(doc.path(), "doc.md");
        assert_eq!(doc.collection(), &collection);
        assert_eq!(
            doc.text().await.unwrap().export(&mut None).as_deref(),
            Some("foo")
        );

        // Document with metadata
        let doc = Document::open(collection.clone(), &dir.join("doc2.md"))
            .await
            .unwrap();
        assert_eq!(doc.path(), "doc2.md");
        assert_eq!(doc.collection(), &collection);
        assert_eq!(doc.metadata, metadata);
        assert_eq!(
            doc.text().await.unwrap().export(&mut None).as_deref(),
            Some("foo")
        );
    }

    #[tokio::test]
    async fn iter_chunks() {
        let dir = TempTree::new(fs_tree! {
            COLLECTION_CONFIG_DIR => {},
            "doc.md" => "hello world",
        })
        .await
        .unwrap();
        let collection = Collection::open(&dir).await.unwrap();
        let mut doc = Document::open(collection.clone(), &dir.join("doc.md"))
            .await
            .unwrap();

        assert_eq!(
            doc.text().await.unwrap().export(&mut None).as_deref(),
            Some("hello world")
        );

        let chunker: Comp<dyn Chunker> = TryIntoComp(FixedSizeChunkerExtension::new(5))
            .try_into()
            .unwrap();
        {
            let mut text = doc.chunked_text(&chunker).await.unwrap();
            let chunk_texts: Vec<String> = text
                .chunks()
                .map(|chunk| chunk.content().to_string())
                .collect();
            assert_eq!(chunk_texts, vec!["hello", " worl", "d"]);

            let embedder_id = crate::embedding::test_utils::test_embedder_id();
            let mut n = 0;
            for mut part in text.parts_mut() {
                for chunk in part.chunks_mut() {
                    assert!(chunk.embedding(&embedder_id).is_none());
                    chunk.set_embedding(&embedder_id, Embedding::from(vec![n as f32]));
                    n += 1;
                }
            }
        }
        doc.save(OnTextConflict::Fail).await.unwrap();

        // Embeddings must survive a reload from disk
        let mut reopened = Document::open(collection.clone(), &dir.join("doc.md"))
            .await
            .unwrap();
        let mut text = reopened.chunked_text(&chunker).await.unwrap();
        let embedder_id = crate::embedding::test_utils::test_embedder_id();
        let embeddings: Vec<_> = text
            .parts_mut()
            .flat_map(|mut part| {
                part.chunks_mut()
                    .iter()
                    .map(|chunk| chunk.embedding(&embedder_id).cloned())
                    .collect::<Vec<_>>()
            })
            .collect();
        assert_eq!(
            embeddings,
            vec![
                Some(Embedding::from(vec![0.0])),
                Some(Embedding::from(vec![1.0])),
                Some(Embedding::from(vec![2.0])),
            ]
        );
    }

    #[tokio::test]
    async fn chunked_text_exposes_chunks_of_text() {
        let dir = TempTree::new(fs_tree! {
            "doc.md" => "hello world",
        })
        .await
        .unwrap();
        let collection = Collection::open(&dir).await.unwrap();
        let mut doc = Document::open(collection.clone(), &dir.join("doc.md"))
            .await
            .unwrap();
        let chunker = TryIntoComp(FixedSizeChunkerExtension::new(5))
            .try_into()
            .unwrap();

        let text = doc.chunked_text(&chunker).await.unwrap();
        let chunk_texts: Vec<String> = text.chunks().map(|c| c.content().to_string()).collect();
        assert_eq!(chunk_texts, vec!["hello", " worl", "d"]);

        // Repeated calls with the same chunker return the same chunks
        let text = doc.chunked_text(&chunker).await.unwrap();
        let chunk_texts: Vec<String> = text.chunks().map(|c| c.content().to_string()).collect();
        assert_eq!(chunk_texts, vec!["hello", " worl", "d"]);
    }

    #[tokio::test]
    async fn loaded_text_exposes_chunks_after_chunked_text() {
        let dir = TempTree::new(fs_tree! {
            "doc.md" => "hello world",
        })
        .await
        .unwrap();
        let collection = Collection::open(&dir).await.unwrap();
        let mut doc = Document::open(collection.clone(), &dir.join("doc.md"))
            .await
            .unwrap();
        let chunker: Comp<dyn Chunker> = TryIntoComp(FixedSizeChunkerExtension::new(5))
            .try_into()
            .unwrap();
        let id = crate::extension::Id::<dyn Chunker>::from(&chunker);
        doc.chunked_text(&chunker).await.unwrap();

        let text = doc.loaded_text(&id).unwrap();
        let chunk_texts: Vec<String> = text.chunks().map(|c| c.content().to_string()).collect();
        assert_eq!(chunk_texts, vec!["hello", " worl", "d"]);
    }

    #[tokio::test]
    async fn loaded_text_reports_chunker_not_loaded() {
        let dir = TempTree::new(fs_tree! {
            "doc.md" => "hello world",
        })
        .await
        .unwrap();
        let collection = Collection::open(&dir).await.unwrap();
        let mut doc = Document::open(collection.clone(), &dir.join("doc.md"))
            .await
            .unwrap();
        let chunker: Comp<dyn Chunker> = TryIntoComp(FixedSizeChunkerExtension::new(5))
            .try_into()
            .unwrap();
        let other: Comp<dyn Chunker> = TryIntoComp(FixedSizeChunkerExtension::new(3))
            .try_into()
            .unwrap();
        let id = crate::extension::Id::<dyn Chunker>::from(&chunker);
        let other_id = crate::extension::Id::<dyn Chunker>::from(&other);

        assert!(matches!(
            doc.loaded_text(&id),
            Err(GetChunkedTextError::CacheNotLoaded)
        ));

        // Chunks loaded for one chunker do not make another chunker's chunks available
        doc.chunked_text(&other).await.unwrap();
        assert!(matches!(
            doc.loaded_text(&id),
            Err(GetChunkedTextError::CacheNotLoaded)
        ));
        assert!(doc.loaded_text(&other_id).is_ok());
    }

    #[tokio::test]
    async fn loaded_text_reports_cache_outdated_after_text_change() {
        let dir = TempTree::new(fs_tree! {
            "doc.md" => "hello world",
        })
        .await
        .unwrap();
        let collection = Collection::open(&dir).await.unwrap();
        let mut doc = Document::open(collection.clone(), &dir.join("doc.md"))
            .await
            .unwrap();
        let chunker: Comp<dyn Chunker> = TryIntoComp(FixedSizeChunkerExtension::new(5))
            .try_into()
            .unwrap();
        let id = crate::extension::Id::<dyn Chunker>::from(&chunker);
        doc.chunked_text(&chunker).await.unwrap();

        add_part(&mut doc, "extra", " more").await;

        assert!(matches!(
            doc.loaded_text(&id),
            Err(GetChunkedTextError::CacheOutdated)
        ));
    }

    #[tokio::test]
    async fn chunked_text_reports_chunker_failure() {
        let dir = TempTree::new(fs_tree! {
            "doc.md" => "hello world",
        })
        .await
        .unwrap();
        let collection = Collection::open(&dir).await.unwrap();
        let mut doc = Document::open(collection.clone(), &dir.join("doc.md"))
            .await
            .unwrap();
        // Chunk size 0 makes the test chunker fail
        let chunker = TryIntoComp(FixedSizeChunkerExtension::new(0))
            .try_into()
            .unwrap();

        let result = doc.chunked_text(&chunker).await;
        assert!(matches!(
            result,
            Err(ChunkDocumentError::Chunker(ChunkerError::Configuration(_)))
        ));
    }

    #[tokio::test]
    async fn chunked_text_reports_unreadable_chunk_cache() {
        let dir = TempTree::new(fs_tree! {
            COLLECTION_CONFIG_DIR => {},
            "doc.md" => "hello world",
        })
        .await
        .unwrap();
        let chunker: Comp<dyn Chunker> = TryIntoComp(FixedSizeChunkerExtension::new(5))
            .try_into()
            .unwrap();
        // Corrupt the chunk cache file that the chunker would load from
        let cache_dir = dir
            .join(COLLECTION_CONFIG_DIR)
            .join(CACHE_DIR)
            .join("doc.md");
        std::fs::create_dir_all(&cache_dir).unwrap();
        let alias = crate::extension::Id::<dyn Chunker>::from(&chunker).lossy_alias();
        std::fs::write(cache_dir.join(format!("{alias}.json")), "not json").unwrap();

        let collection = Collection::open(&dir).await.unwrap();
        let mut doc = Document::open(collection.clone(), &dir.join("doc.md"))
            .await
            .unwrap();

        let result = doc.chunked_text(&chunker).await;
        assert!(matches!(result, Err(ChunkDocumentError::Io(_))));
    }

    #[tokio::test]
    async fn doc_text_hash() {
        let dir = TempTree::new(fs_tree! {
            "doc.md" => "hello world",
        })
        .await
        .unwrap();
        let collection = Collection::open(&dir).await.unwrap();
        let mut doc = Document::open(collection.clone(), &dir.join("doc.md"))
            .await
            .unwrap();
        let initial_doc_hash = doc.doc_hash().await.unwrap();
        let mut text = doc.text_mut().await.unwrap();
        let initial_text_hash = text.hash();

        // Update text and check that hashes change
        text.parts_mut().next().unwrap().content_mut().push_str("!");
        let updated_text_hash = text.hash();
        let updated_doc_hash = doc.doc_hash().await.unwrap();

        assert_ne!(initial_text_hash, updated_text_hash);
        assert_ne!(initial_doc_hash, updated_doc_hash);
    }

    #[tokio::test]
    async fn doc_hash_is_stable_without_metadata() {
        let dir = TempTree::new(fs_tree! {
            "doc.md" => "hello world",
        })
        .await
        .unwrap();
        let first = open_doc(&dir, "doc.md").await.doc_hash().await.unwrap();
        let second = open_doc(&dir, "doc.md").await.doc_hash().await.unwrap();
        assert_eq!(first, second);
    }

    #[tokio::test]
    #[test_log::test]
    async fn save_both_in_source_file() {
        let dir: TempTree<'_> = TempTree::new(fs_tree! {
            "doc.md" => "",
        })
        .await
        .unwrap();
        let collection = Collection::open(&dir).await.unwrap();
        let mut doc = Document::open(collection.clone(), &dir.join("doc.md"))
            .await
            .unwrap();

        // Metadata may only be changed once the text is loaded
        doc.text().await.unwrap();
        // Set locations
        doc.metadata.required_permissions = Some(vec![]);
        // Set text
        doc.text
            .get_mut()
            .unwrap()
            .current
            .import(Some("Hello world"), None);

        // Save
        doc.save(OnTextConflict::Fail).await.unwrap();

        // Check source file
        let content = fs::read_to_string(&dir.join("doc.md")).await.unwrap();
        let expected_metadata = serde_yaml_ng::to_string(&doc.metadata).unwrap();
        assert_eq!(
            content,
            format!("---\n{}---\nHello world", expected_metadata)
        );
    }

    #[tokio::test]
    #[test_log::test]
    async fn save_text_in_source_metadata_in_sidecar() {
        let dir = TempTree::new(fs_tree! {
            "doc.txt" => "",
        })
        .await
        .unwrap();
        let collection = Collection::open(&dir).await.unwrap();
        let mut doc = Document::open(collection.clone(), &dir.join("doc.txt"))
            .await
            .unwrap();

        doc.create_sidecar(TextLocation::Source).await.unwrap();
        // Set text
        doc.text
            .get_mut()
            .unwrap()
            .current
            .import(Some("Hello world"), None);

        // Save
        doc.save(OnTextConflict::Fail).await.unwrap();

        // Check source file has text
        let source_content = fs::read_to_string(&dir.join("doc.txt")).await.unwrap();
        assert_eq!(source_content, "Hello world");

        // Check metadata file
        let metadata_content = fs::read_to_string(&dir.join("doc.md")).await.unwrap();
        assert_eq!(
            metadata_content,
            "---\nsidecar_for: txt\ntext: source\n---\n"
        );
    }

    #[tokio::test]
    #[test_log::test]
    async fn save_both_in_sidecar() {
        let dir = TempTree::new(fs_tree! {
            "doc.pdf" => "",
        })
        .await
        .unwrap();
        let collection = Collection::open(&dir).await.unwrap();
        let mut doc = Document::open(collection.clone(), &dir.join("doc.pdf"))
            .await
            .unwrap();

        doc.create_sidecar(TextLocation::Sidecar).await.unwrap();
        // Set text
        doc.text
            .get_mut()
            .unwrap()
            .current
            .import(Some("Hello world"), None);

        // Save
        doc.save(OnTextConflict::Fail).await.unwrap();

        // Check source file is empty or unchanged
        let source_content = fs::read_to_string(&dir.join("doc.pdf")).await.unwrap();
        assert_eq!(source_content, "");

        // Check metadata file has both
        let metadata_content = fs::read_to_string(&dir.join("doc.md")).await.unwrap();
        assert_eq!(
            metadata_content,
            "---\nsidecar_for: pdf\ntext: sidecar\n---\nHello world"
        );
    }

    #[tokio::test]
    #[test_log::test]
    async fn save_chunk_cache() {
        let dir = TempTree::new(fs_tree! {
            COLLECTION_CONFIG_DIR => {},
            "folder" => {
                "doc.md" => "hello world",
            },
        })
        .await
        .unwrap();
        let mut doc = open_doc(&dir, "folder/doc.md").await;
        let chunker: Comp<dyn Chunker> = TryIntoComp(FixedSizeChunkerExtension::new(5))
            .try_into()
            .unwrap();
        let id = Id::<dyn Chunker>::from(&chunker);
        doc.chunked_text(&chunker).await.unwrap();

        doc.save(OnTextConflict::Fail).await.unwrap();

        let path = format!(
            "{COLLECTION_CONFIG_DIR}/{CACHE_DIR}/folder/doc.md/{}.json",
            id.lossy_alias()
        );
        let saved: cache::ChunkCache = serde_json::from_str(&read_file(&dir, &path).await).unwrap();
        assert!(saved.is_for(&id));
    }

    #[tokio::test]
    async fn chunk_cache_is_not_saved_in_plain_folder() {
        let dir = TempTree::new(fs_tree! {
            "doc.md" => "hello world",
        })
        .await
        .unwrap();
        let mut doc = open_doc(&dir, "doc.md").await;
        let chunker: Comp<dyn Chunker> = TryIntoComp(FixedSizeChunkerExtension::new(5))
            .try_into()
            .unwrap();
        doc.chunked_text(&chunker).await.unwrap();

        doc.save(OnTextConflict::Fail).await.unwrap();

        let names: Vec<_> = std::fs::read_dir(dir.join(""))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, ["doc.md"]);
        // Still available in memory
        let id = Id::<dyn Chunker>::from(&chunker);
        assert_eq!(doc.loaded_text(&id).unwrap().chunks().count(), 3);
    }

    #[tokio::test]
    #[test_log::test]
    async fn save_multiple_text_parts() {
        let dir = TempTree::new(fs_tree! {
            "doc.md" => "",
        })
        .await
        .unwrap();
        let collection = Collection::open(&dir).await.unwrap();
        let mut doc = Document::open(collection.clone(), &dir.join("doc.md"))
            .await
            .unwrap();

        // Ensure metadata is saved
        // Metadata may only be changed once the text is loaded
        doc.text().await.unwrap();
        doc.metadata.required_permissions = Some(vec![]);

        // Set text parts
        let text: TextData = vec![
            PartBuf::new("part1", "Hello"),
            PartBuf::new("part2", "world"),
        ]
        .into_iter()
        .collect();
        doc.text.get_mut().unwrap().current = text;

        // Save
        doc.save(OnTextConflict::Fail).await.unwrap();

        // Check metadata file has both text parts
        let file_content = fs::read_to_string(&dir.join("doc.md")).await.unwrap();
        assert_eq!(
            file_content,
            "---\ndoc_parts: part\nrequired_permissions: []\n---\n<milestone unit=\"part\" n=\"part1\" />\nHello\n<milestone unit=\"part\" n=\"part2\" />\nworld\n",
        );
    }

    // The following 7 tests cover the different constellations of original content (UTF-8 or
    // binary), text content (UTF-8, if any) and metadata (YAML, if any) that the current
    // implementation is designed to support. The possibilities may be grouped by source
    // content as follows:
    //
    // ## Source is Markdown
    // - no binary content
    // - text is always in source file
    // - metadata may be in source file or missing
    //
    // ## Source is UTF-8 but not Markdown (e.g., CSV)
    // - no binary content
    // - text is always in source file
    // - metadata may be in sidecar or missing (metadata in source file is not
    //   supported for non-Markdown files)
    //
    // ## Source is binary (or not guaranteed to be UTF-8)
    // - source file contains binary content, no text content
    // - text (e.g., OCRed or transcribed) may be in sidecar or missing
    // - metadata may be in sidecar or missing; if a sidecar exists, it must
    //   contain metadata and not text only
    //
    // Across all constellations, the implementation should infer which elements exist and where
    // they are located, even if metadata does not specify these details.
    //
    // Moreover, the implementation should not modify files unexpectedly. Sidecars should
    // not be created or updated implicitly when opening a document. When a document is loaded
    // and then saved without changes, files should remain unchanged.

    #[tokio::test]
    #[test_log::test]
    async fn markdown_without_metadata() {
        let dir = TempTree::new(fs_tree! {
            "doc.md" => "hello world",
        })
        .await
        .unwrap();
        let collection = Collection::open(&dir).await.unwrap();

        // Load document
        let mut doc = Document::open(collection.clone(), &dir.join("doc.md"))
            .await
            .unwrap();
        assert_eq!(doc.path(), "doc.md");
        assert_eq!(
            doc.text().await.unwrap().export(&mut None).as_deref(),
            Some("hello world")
        );

        // Save document
        doc.save(OnTextConflict::Fail).await.unwrap();

        // File(s) must be unchanged
        let content = fs::read_to_string(&dir.join("doc.md")).await.unwrap();
        assert_eq!(content, "hello world");
        let metadata_path = dir.join("doc.md.md");
        assert_eq!(fs::try_exists(metadata_path).await.unwrap(), false);
    }

    #[tokio::test]
    #[test_log::test]
    async fn markdown_with_integrated_metadata() {
        let dir = TempTree::new(fs_tree! {
            "doc.md" => "---\nmime: text/markdown\nrequired_permissions: []\n---\nhello world",
        })
        .await
        .unwrap();
        let collection = Collection::open(&dir).await.unwrap();

        // Load document
        let mut doc = Document::open(collection.clone(), &dir.join("doc.md"))
            .await
            .unwrap();
        assert_eq!(doc.path(), "doc.md");
        assert_eq!(
            doc.text().await.unwrap().export(&mut None).as_deref(),
            Some("hello world")
        );
        assert!(doc.permissions_required().is_empty());

        // Save document
        doc.save(OnTextConflict::Fail).await.unwrap();

        // File(s) must be unchanged
        let content = fs::read_to_string(&dir.join("doc.md")).await.unwrap();
        assert_eq!(
            content,
            "---\nmime: text/markdown\nrequired_permissions: []\n---\nhello world"
        );
    }

    #[tokio::test]
    #[test_log::test]
    async fn csv_without_metadata() {
        let dir = TempTree::new(fs_tree! {
            "doc.csv" => "a,b,c\n1,2,3",
        })
        .await
        .unwrap();
        let collection = Collection::open(&dir).await.unwrap();

        // Load document
        let mut doc = Document::open(collection.clone(), &dir.join("doc.csv"))
            .await
            .unwrap();
        assert_eq!(doc.path(), "doc.csv");
        assert_eq!(
            doc.text().await.unwrap().export(&mut None).as_deref(),
            Some("a,b,c\n1,2,3")
        );

        // Save document
        doc.save(OnTextConflict::Fail).await.unwrap();

        // File(s) must be unchanged
        let content = fs::read_to_string(&dir.join("doc.csv")).await.unwrap();
        assert_eq!(content, "a,b,c\n1,2,3");
        let metadata_path = dir.join("doc.md");
        assert_eq!(fs::try_exists(metadata_path).await.unwrap(), false);
    }

    #[tokio::test]
    #[test_log::test]
    async fn csv_with_sidecar() {
        let dir = TempTree::new(fs_tree! {
            "doc.csv" => "a,b,c\n1,2,3",
            "doc.md" => "---\nsidecar_for: csv\ntext: source\nmime: text/csv\nrequired_permissions: []\n---\n",
        }).await.unwrap();
        let collection = Collection::open(&dir).await.unwrap();

        // Load document
        let mut doc = Document::open(collection.clone(), &dir.join("doc.csv"))
            .await
            .unwrap();
        assert_eq!(doc.path(), "doc.csv");
        assert_eq!(
            doc.text().await.unwrap().export(&mut None).as_deref(),
            Some("a,b,c\n1,2,3")
        );
        assert!(doc.permissions_required().is_empty());

        // Save document
        doc.save(OnTextConflict::Fail).await.unwrap();

        // File(s) must be unchanged
        let content = fs::read_to_string(&dir.join("doc.csv")).await.unwrap();
        assert_eq!(content, "a,b,c\n1,2,3");
        let metadata = fs::read_to_string(&dir.join("doc.md")).await.unwrap();
        assert_eq!(
            metadata,
            "---\nsidecar_for: csv\ntext: source\nmime: text/csv\nrequired_permissions: []\n---\n"
        );
    }

    #[tokio::test]
    #[test_log::test]
    async fn pdf_without_text_or_metadata() {
        let dir = TempTree::new(fs_tree! {
            "doc.pdf" => "%PDF-1.4\n%âãÏÓ\n1 0 obj\n<< /Type /Catalog >>\nendobj\ntrailer\n<< /Root 1 0 R >>\n%%EOF",
        }).await.unwrap();
        let collection = Collection::open(&dir).await.unwrap();

        // Load document
        let mut doc = Document::open(collection.clone(), &dir.join("doc.pdf"))
            .await
            .unwrap();
        assert_eq!(doc.path(), "doc.pdf");
        assert_eq!(doc.text().await.unwrap().export(&mut None), None);

        // Save document
        doc.save(OnTextConflict::Fail).await.unwrap();

        // File(s) must be unchanged
        let content = fs::read_to_string(&dir.join("doc.pdf")).await.unwrap();
        assert_eq!(
            content,
            "%PDF-1.4\n%âãÏÓ\n1 0 obj\n<< /Type /Catalog >>\nendobj\ntrailer\n<< /Root 1 0 R >>\n%%EOF"
        );
        let metadata_path = dir.join("doc.md");
        assert_eq!(fs::try_exists(metadata_path).await.unwrap(), false);
    }

    #[tokio::test]
    #[test_log::test]
    async fn pdf_with_metadata_without_text() {
        let dir = TempTree::new(fs_tree! {
            "doc.pdf" => "%PDF-1.4\n%âãÏÓ\n1 0 obj\n<< /Type /Catalog >>\nendobj\ntrailer\n<< /Root 1 0 R >>\n%%EOF",
            "doc.md" => "---\nsidecar_for: pdf\ntext: sidecar\nmime: application/pdf\nrequired_permissions: []\n---\n",
        }).await.unwrap();
        let collection = Collection::open(&dir).await.unwrap();

        // Load document
        let mut doc = Document::open(collection.clone(), &dir.join("doc.pdf"))
            .await
            .unwrap();
        assert_eq!(doc.path(), "doc.pdf");
        assert_eq!(doc.text().await.unwrap().export(&mut None), None);
        assert!(doc.permissions_required().is_empty());

        // Save document
        doc.save(OnTextConflict::Fail).await.unwrap();

        // File(s) must be unchanged
        let content = fs::read_to_string(&dir.join("doc.pdf")).await.unwrap();
        assert_eq!(
            content,
            "%PDF-1.4\n%âãÏÓ\n1 0 obj\n<< /Type /Catalog >>\nendobj\ntrailer\n<< /Root 1 0 R >>\n%%EOF"
        );
        let metadata = fs::read_to_string(&dir.join("doc.md")).await.unwrap();
        assert_eq!(
            metadata,
            "---\nsidecar_for: pdf\ntext: sidecar\nmime: application/pdf\nrequired_permissions: []\n---\n"
        );
    }

    #[tokio::test]
    #[test_log::test]
    async fn pdf_with_text_and_metadata() {
        let dir = TempTree::new(fs_tree! {
            "doc.pdf" => "%PDF-1.4\n%âãÏÓ\n1 0 obj\n<< /Type /Catalog >>\nendobj\ntrailer\n<< /Root 1 0 R >>\n%%EOF",
            "doc.md" => "---\nsidecar_for: pdf\ntext: sidecar\nmime: application/pdf\nrequired_permissions: []\n---\nHello world",
        }).await.unwrap();
        let collection = Collection::open(&dir).await.unwrap();

        // Load document
        let mut doc = Document::open(collection.clone(), &dir.join("doc.pdf"))
            .await
            .unwrap();
        assert_eq!(doc.path(), "doc.pdf");
        assert_eq!(
            doc.text().await.unwrap().export(&mut None).as_deref(),
            Some("Hello world")
        );
        assert!(doc.permissions_required().is_empty());

        // Save document
        doc.save(OnTextConflict::Fail).await.unwrap();

        // File(s) must be unchanged
        let content = fs::read_to_string(&dir.join("doc.pdf")).await.unwrap();
        assert_eq!(
            content,
            "%PDF-1.4\n%âãÏÓ\n1 0 obj\n<< /Type /Catalog >>\nendobj\ntrailer\n<< /Root 1 0 R >>\n%%EOF"
        );
        let metadata = fs::read_to_string(&dir.join("doc.md")).await.unwrap();
        assert_eq!(
            metadata,
            "---\nsidecar_for: pdf\ntext: sidecar\nmime: application/pdf\nrequired_permissions: []\n---\nHello world"
        );
    }

    #[tokio::test]
    #[test_log::test]
    async fn create_fails_when_parent_directory_is_missing() {
        let dir = TempTree::new(fs_tree! {}).await.unwrap();
        let collection = Collection::open(&dir).await.unwrap();

        let err = Document::create(
            collection,
            &dir.join("missing").join("doc.md"),
            NewSource::Empty,
            Some(&[]),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, AccessLibraryError::DirectoryNotFound(_)),
            "{err}"
        );
    }

    #[tokio::test]
    #[test_log::test]
    async fn create_markdown_with_text_and_metadata_in_same_file() {
        let dir = TempTree::new(fs_tree! {}).await.unwrap();
        let collection = Collection::open(&dir).await.unwrap();

        let mut doc = Document::create(
            collection.clone(),
            &dir.join("doc.md"),
            NewSource::Empty,
            Some(&[]),
        )
        .await
        .unwrap();
        doc.text
            .get_mut()
            .unwrap()
            .current
            .import(Some("Hello world"), None);
        doc.save(OnTextConflict::Fail).await.unwrap();

        let content = fs::read_to_string(&dir.join("doc.md")).await.unwrap();
        let expected_metadata = serde_yaml_ng::to_string(&doc.metadata).unwrap();
        assert_eq!(
            content,
            format!("---\n{}---\nHello world", expected_metadata)
        );
        assert!(!fs::try_exists(dir.join("doc.md.md")).await.unwrap());

        let reopened = Document::open(collection, &dir.join("doc.md"))
            .await
            .unwrap();
        assert_eq!(reopened.metadata(), doc.metadata());
        assert_eq!(
            reopened.text().await.unwrap().export(&mut None).as_deref(),
            Some("Hello world")
        );
    }

    #[tokio::test]
    #[test_log::test]
    async fn create_does_not_overwrite_existing_file() {
        let dir = TempTree::new(fs_tree! {
            "doc.md" => "keep me",
        })
        .await
        .unwrap();
        let collection = Collection::open(&dir).await.unwrap();

        let err = Document::create(collection, &dir.join("doc.md"), NewSource::Empty, Some(&[]))
            .await
            .unwrap_err();
        assert!(
            matches!(err, AccessLibraryError::FileAlreadyExists(_)),
            "{err}"
        );
        assert_eq!(
            fs::read_to_string(&dir.join("doc.md")).await.unwrap(),
            "keep me"
        );
    }

    #[tokio::test]
    #[test_log::test]
    async fn create_binary_document_from_copied_file() {
        let src = TempTree::new(fs_tree! {
            "scan.png" => b"png-bytes",
        })
        .await
        .unwrap();
        let dir = TempTree::new(fs_tree! {}).await.unwrap();
        let collection = Collection::open(&dir).await.unwrap();

        let doc = Document::create(
            collection.clone(),
            &dir.join("scan.png"),
            NewSource::CopyFrom(src.join("scan.png")),
            Some(&[]),
        )
        .await
        .unwrap();

        assert_eq!(doc.mime(), mime::IMAGE_PNG);
        assert_eq!(fs::read(&dir.join("scan.png")).await.unwrap(), b"png-bytes");
        assert!(fs::try_exists(dir.join("scan.md")).await.unwrap());

        let reopened = Document::open(collection, &dir.join("scan.png"))
            .await
            .unwrap();
        assert_eq!(reopened.metadata(), doc.metadata());
    }

    #[tokio::test]
    #[test_log::test]
    async fn create_text_document_from_bytes_keeps_content() {
        let dir = TempTree::new(fs_tree! {}).await.unwrap();
        let collection = Collection::open(&dir).await.unwrap();

        let doc = Document::create(
            collection,
            &dir.join("notes.txt"),
            NewSource::Bytes(&b"first line\nsecond line\n".to_vec()),
            Some(&[]),
        )
        .await
        .unwrap();

        // `create` must load a text source's content before saving, because
        // saving rewrites the source file from the document's text.
        assert_eq!(
            doc.text().await.unwrap().export(&mut None).as_deref(),
            Some("first line\nsecond line\n")
        );
        assert_eq!(
            fs::read_to_string(&dir.join("notes.txt")).await.unwrap(),
            "first line\nsecond line\n"
        );
    }

    #[tokio::test]
    #[test_log::test]
    async fn create_from_missing_source_file_leaves_nothing_behind() {
        let dir = TempTree::new(fs_tree! {}).await.unwrap();
        let collection = Collection::open(&dir).await.unwrap();

        let err = Document::create(
            collection,
            &dir.join("scan.png"),
            NewSource::CopyFrom(dir.join("missing.png")),
            Some(&[]),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, AccessLibraryError::FileNotFound(_)), "{err}");
        assert!(!fs::try_exists(dir.join("scan.png")).await.unwrap());
        assert!(!fs::try_exists(dir.join("scan.md")).await.unwrap());
    }

    #[tokio::test]
    #[test_log::test]
    async fn create_keeps_existing_sidecar_when_source_is_missing() {
        for name in ["scan.md", "scan.png.md"] {
            let orphan = sidecar_file("png", "image/png", "public", "only copy");
            let dir = TempTree::new(fs_tree! {
                name => { orphan.clone() },
            })
            .await
            .unwrap();

            let err = create_doc(&dir, "scan.png").await.unwrap_err();
            assert!(
                matches!(err, AccessLibraryError::FileAlreadyExists(_)),
                "{err}"
            );
            assert_eq!(read_file(&dir, name).await, orphan);
            assert!(!dir.join("scan.png").exists());
        }
    }

    #[tokio::test]
    #[test_log::test]
    async fn unknown_permission_name_is_an_error() {
        let dir = TempTree::new(fs_tree! {
            "doc.md" => "---\nmime: text/markdown\nrequired_permissions: [no-such-permission]\n---\nhello",
        })
        .await
        .unwrap();
        let collection = Collection::open(&dir).await.unwrap();

        let err = Document::open(collection, &dir.join("doc.md"))
            .await
            .unwrap_err();
        assert!(
            matches!(&err, AccessLibraryError::UnknownPermission { name, .. } if name == "no-such-permission"),
            "{err}"
        );
    }

    #[tokio::test]
    #[test_log::test]
    async fn malformed_metadata_block_still_falls_back_to_strict_default() {
        let dir = TempTree::new(fs_tree! {
            "doc.md" => "---\nid: [unclosed\n---\nhello",
        })
        .await
        .unwrap();
        let collection = Collection::open(&dir).await.unwrap();

        let doc = Document::open(collection, &dir.join("doc.md"))
            .await
            .unwrap();
        assert_eq!(doc.permissions_required(), &[ON_DEVICE]);
    }

    #[tokio::test]
    #[test_log::test]
    async fn legacy_metadata_without_permissions_gets_collection_default() {
        let dir = TempTree::new(fs_tree! {
            "doc.md" => "---\nmime: text/markdown\n---\nhello world",
        })
        .await
        .unwrap();
        let collection = Collection::open(&dir).await.unwrap();

        let mut doc = Document::open(collection.clone(), &dir.join("doc.md"))
            .await
            .unwrap();
        assert_eq!(doc.permissions_required(), &[ON_DEVICE]);

        // The document stays restricted after saving.
        doc.save(OnTextConflict::Fail).await.unwrap();
        let reopened = Document::open(collection, &dir.join("doc.md"))
            .await
            .unwrap();
        assert_eq!(reopened.permissions_required(), &[ON_DEVICE]);
    }

    #[tokio::test]
    #[test_log::test]
    async fn create_document_stores_requested_permissions() {
        use crate::permissions::{Actor, Authorized, Permission};

        let dir = TempTree::new(fs_tree! {}).await.unwrap();
        let collection = Collection::open(&dir).await.unwrap();
        let folder = collection.root();

        folder
            .create_document("default.md", NewSource::Empty, None)
            .await
            .unwrap();
        folder
            .create_document("public.md", NewSource::Empty, Some(&[PUBLIC]))
            .await
            .unwrap();
        folder
            .create_document("open.md", NewSource::Empty, Some(&[]))
            .await
            .unwrap();
        folder
            .create_document("redundant.md", NewSource::Empty, Some(&[PUBLIC, ON_DEVICE]))
            .await
            .unwrap();

        let default = Document::open(collection.clone(), &dir.join("default.md"))
            .await
            .unwrap();
        assert_eq!(default.permissions_required(), &[ON_DEVICE]);
        assert!(!Actor(Vec::<Permission>::new()).may_access(&default));

        let public = Document::open(collection.clone(), &dir.join("public.md"))
            .await
            .unwrap();
        assert_eq!(public.permissions_required(), &[PUBLIC]);

        let redundant = Document::open(collection.clone(), &dir.join("redundant.md"))
            .await
            .unwrap();
        assert_eq!(redundant.permissions_required(), &[ON_DEVICE]);

        let open = Document::open(collection, &dir.join("open.md"))
            .await
            .unwrap();
        assert!(open.permissions_required().is_empty());
        assert!(Actor(Vec::<Permission>::new()).may_access(&open));
    }

    #[tokio::test]
    #[test_log::test]
    async fn save_refuses_to_drop_non_default_permissions_from_inferred_metadata() {
        let dir = TempTree::new(fs_tree! {
            "notes.txt" => "hello",
        })
        .await
        .unwrap();
        let collection = Collection::open(&dir).await.unwrap();
        let mut doc = Document::open(collection, &dir.join("notes.txt"))
            .await
            .unwrap();
        assert_eq!(doc.storage, Storage::None);

        // Metadata may only be changed once the text is loaded
        doc.text().await.unwrap();
        doc.metadata.required_permissions = Some(vec![]);
        doc.text
            .get_mut()
            .unwrap()
            .current
            .import(Some("changed"), None);
        let err = doc.save(OnTextConflict::Fail).await.unwrap_err();
        assert!(
            matches!(err, AccessLibraryError::PermissionsNotStorable(_)),
            "{err}"
        );

        assert_eq!(
            fs::read_to_string(&dir.join("notes.txt")).await.unwrap(),
            "hello"
        );
        assert!(!fs::try_exists(dir.join("notes.md")).await.unwrap());
    }

    // Lazy loading

    const PDF: &[u8] = b"%PDF";
    const INVALID_UTF8: &[u8] = b"\xff\xfe";

    /// Contents of a Markdown file with its metadata in front matter.
    fn markdown_file(permission: &str, text: &str) -> String {
        format!("---\nmime: text/markdown\nrequired_permissions: [{permission}]\n---\n{text}")
    }

    /// Contents of a sidecar. The text is in the source file if that is a text file.
    fn sidecar_file(extension: &str, mime: &str, permission: &str, text: &str) -> String {
        let location = if mime.starts_with("text/") {
            "source"
        } else {
            "sidecar"
        };
        format!(
            "---\nsidecar_for: {extension}\ntext: {location}\nmime: {mime}\nrequired_permissions: [{permission}]\n---\n{text}"
        )
    }

    async fn try_open_doc(dir: &TempTree<'_>, name: &str) -> Result<Document, AccessLibraryError> {
        let collection = Collection::open(dir).await.unwrap();
        Document::open(collection, &dir.join(name)).await
    }

    async fn create_doc(dir: &TempTree<'_>, name: &str) -> Result<Document, AccessLibraryError> {
        let collection = Collection::open(dir).await.unwrap();
        Document::create(
            collection,
            &dir.join(name),
            NewSource::Bytes(b"content"),
            Some(&[]),
        )
        .await
    }

    async fn read_file(dir: &TempTree<'_>, name: &str) -> String {
        fs::read_to_string(dir.join(name)).await.unwrap()
    }

    async fn open_doc(dir: &TempTree<'_>, name: &str) -> Document {
        try_open_doc(dir, name).await.unwrap()
    }

    async fn add_part(doc: &mut Document, id: &str, content: &str) {
        let mut text = doc.text_mut().await.unwrap();
        let mut parts = text.to_parts();
        parts.push(PartBuf::new(id, content));
        text.set_parts(parts).unwrap();
    }

    async fn read_text(doc: &Document) -> Option<String> {
        doc.text().await.unwrap().export(&mut None)
    }

    async fn assert_changed_on_disk(doc: &Document) {
        let result = doc.text().await.map(|text| text.export(&mut None));
        assert!(
            matches!(result, Err(AccessLibraryError::ChangedOnDisk(_))),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn text_loads_on_first_use() {
        let dir = TempTree::new(fs_tree! {
            "doc.md" => "hello world",
        })
        .await
        .unwrap();

        let doc = open_doc(&dir, "doc.md").await;
        assert!(doc.text.get().is_none());

        assert_eq!(read_text(&doc).await.as_deref(), Some("hello world"));
        assert!(doc.text.get().is_some());
    }

    #[tokio::test]
    async fn text_mut_loads_on_first_use() {
        let dir = TempTree::new(fs_tree! {
            "doc.md" => "hello world",
        })
        .await
        .unwrap();

        let mut doc = open_doc(&dir, "doc.md").await;
        assert!(doc.text.get().is_none());

        let mut text = doc.text_mut().await.unwrap();
        assert_eq!(text.parts_mut().next().unwrap().content(), "hello world");
    }

    #[tokio::test]
    async fn chunked_text_loads_on_first_use() {
        let dir = TempTree::new(fs_tree! {
            "doc.md" => "hello world",
        })
        .await
        .unwrap();
        let chunker: Comp<dyn Chunker> = TryIntoComp(FixedSizeChunkerExtension::new(5))
            .try_into()
            .unwrap();

        let mut doc = open_doc(&dir, "doc.md").await;
        assert!(doc.text.get().is_none());

        let text = doc.chunked_text(&chunker).await.unwrap();
        let chunks: Vec<_> = text.chunks().map(|c| c.content().to_string()).collect();
        assert_eq!(chunks, ["hello", " worl", "d"]);
    }

    #[tokio::test]
    async fn open_does_not_read_text_after_front_matter() {
        let dir = TempTree::new(fs_tree! {
            "doc.md" => { [markdown_file("public", "").as_bytes(), INVALID_UTF8].concat() },
        })
        .await
        .unwrap();

        let doc = open_doc(&dir, "doc.md").await;
        assert_eq!(doc.permissions_required(), &[PUBLIC]);
        assert!(doc.text().await.is_err());
    }

    #[tokio::test]
    async fn open_does_not_read_text_in_sidecar() {
        let dir = TempTree::new(fs_tree! {
            "doc.pdf" => PDF,
            "doc.md" => {
                [sidecar_file("pdf", "application/pdf", "public", "").as_bytes(), INVALID_UTF8].concat()
            },
        })
        .await
        .unwrap();

        let doc = open_doc(&dir, "doc.pdf").await;
        assert_eq!(doc.permissions_required(), &[PUBLIC]);
        assert!(doc.text().await.is_err());
    }

    #[tokio::test]
    async fn text_is_refused_after_front_matter_changes() {
        let mut dir = TempTree::new(fs_tree! {
            "doc.md" => { markdown_file("public", "old") },
        })
        .await
        .unwrap();
        let doc = open_doc(&dir, "doc.md").await;

        dir.add(fs_tree! {
            "doc.md" => { markdown_file("on-device", "secret") },
        })
        .await
        .unwrap();
        assert_changed_on_disk(&doc).await;
    }

    #[tokio::test]
    async fn text_is_refused_after_front_matter_is_added() {
        let mut dir = TempTree::new(fs_tree! {
            "doc.md" => "old",
        })
        .await
        .unwrap();
        let doc = open_doc(&dir, "doc.md").await;

        dir.add(fs_tree! {
            "doc.md" => { markdown_file("on-device", "secret") },
        })
        .await
        .unwrap();
        assert_changed_on_disk(&doc).await;
    }

    #[tokio::test]
    async fn text_is_refused_after_sidecar_of_binary_source_changes() {
        let mut dir = TempTree::new(fs_tree! {
            "doc.pdf" => PDF,
            "doc.md" => { sidecar_file("pdf", "application/pdf", "public", "old") },
        })
        .await
        .unwrap();
        let doc = open_doc(&dir, "doc.pdf").await;

        dir.add(fs_tree! {
            "doc.md" => { sidecar_file("pdf", "application/pdf", "on-device", "secret") },
        })
        .await
        .unwrap();
        assert_changed_on_disk(&doc).await;
    }

    #[tokio::test]
    async fn text_is_refused_after_sidecar_of_text_source_changes() {
        let mut dir = TempTree::new(fs_tree! {
            "doc.txt" => "old",
            "doc.md" => { sidecar_file("txt", "text/plain", "public", "") },
        })
        .await
        .unwrap();
        let doc = open_doc(&dir, "doc.txt").await;

        dir.add(fs_tree! {
            "doc.txt" => "secret",
            "doc.md" => { sidecar_file("txt", "text/plain", "on-device", "") },
        })
        .await
        .unwrap();
        assert_changed_on_disk(&doc).await;
    }

    #[tokio::test]
    async fn text_is_refused_after_sidecar_is_added() {
        let mut dir = TempTree::new(fs_tree! {
            "doc.txt" => "old",
        })
        .await
        .unwrap();
        let doc = open_doc(&dir, "doc.txt").await;

        dir.add(fs_tree! {
            "doc.txt" => "secret",
            "doc.md" => { sidecar_file("txt", "text/plain", "on-device", "") },
        })
        .await
        .unwrap();
        assert_changed_on_disk(&doc).await;
    }

    #[tokio::test]
    async fn edited_text_is_loaded_if_front_matter_is_unchanged() {
        let mut dir = TempTree::new(fs_tree! {
            "doc.md" => { markdown_file("public", "old") },
        })
        .await
        .unwrap();
        let doc = open_doc(&dir, "doc.md").await;

        dir.add(fs_tree! {
            "doc.md" => { markdown_file("public", "new") },
        })
        .await
        .unwrap();
        assert_eq!(read_text(&doc).await.as_deref(), Some("new"));
    }

    #[tokio::test]
    async fn edited_text_is_loaded_if_document_has_no_metadata() {
        let mut dir = TempTree::new(fs_tree! {
            "doc.md" => "old",
        })
        .await
        .unwrap();
        let doc = open_doc(&dir, "doc.md").await;

        dir.add(fs_tree! {
            "doc.md" => "new",
        })
        .await
        .unwrap();
        assert_eq!(read_text(&doc).await.as_deref(), Some("new"));
    }

    #[tokio::test]
    async fn save_does_not_overwrite_changed_metadata() {
        let mut dir = TempTree::new(fs_tree! {
            "doc.md" => { markdown_file("public", "old") },
        })
        .await
        .unwrap();
        let mut doc = open_doc(&dir, "doc.md").await;

        let changed = markdown_file("on-device", "new");
        dir.add(fs_tree! {
            "doc.md" => { changed.clone() },
        })
        .await
        .unwrap();

        let result = doc.save(OnTextConflict::Fail).await;
        assert!(
            matches!(result, Err(AccessLibraryError::ChangedOnDisk(_))),
            "{result:?}"
        );
        assert_eq!(
            fs::read_to_string(dir.join("doc.md")).await.unwrap(),
            changed
        );
    }

    #[tokio::test]
    async fn save_does_not_overwrite_unreadable_text() {
        let mut dir = TempTree::new(fs_tree! {
            "doc.md" => { markdown_file("public", "old") },
        })
        .await
        .unwrap();
        let mut doc = open_doc(&dir, "doc.md").await;

        let unreadable = [markdown_file("public", "").as_bytes(), INVALID_UTF8].concat();
        dir.add(fs_tree! {
            "doc.md" => { unreadable.clone() },
        })
        .await
        .unwrap();

        assert!(doc.save(OnTextConflict::Fail).await.is_err());
        assert_eq!(fs::read(dir.join("doc.md")).await.unwrap(), unreadable);
    }

    #[tokio::test]
    async fn save_keeps_unread_text_in_source_file() {
        let dir = TempTree::new(fs_tree! {
            "doc.md" => { markdown_file("public", "hello world") },
        })
        .await
        .unwrap();

        open_doc(&dir, "doc.md")
            .await
            .save(OnTextConflict::Fail)
            .await
            .unwrap();

        let reopened = open_doc(&dir, "doc.md").await;
        assert_eq!(read_text(&reopened).await.as_deref(), Some("hello world"));
    }

    #[tokio::test]
    async fn save_keeps_unread_text_parts_in_sidecar() {
        let dir = TempTree::new(fs_tree! {
            "doc.pdf" => PDF,
            "doc.md" => "---
mime: application/pdf
sidecar_for: pdf
text: sidecar
doc_parts: ''
required_permissions: [public]
---
<milestone unit=\"part\" n=\"1\" />
one
<milestone unit=\"part\" n=\"2\" />
two
",
        })
        .await
        .unwrap();

        open_doc(&dir, "doc.pdf")
            .await
            .save(OnTextConflict::Fail)
            .await
            .unwrap();

        let reopened = open_doc(&dir, "doc.pdf").await;
        let text = reopened.text().await.unwrap();
        let parts: Vec<_> = text.parts().map(|p| (p.id(), p.content())).collect();
        assert_eq!(parts, [(Some("1"), "one"), (Some("2"), "two")]);
        assert_eq!(fs::read(dir.join("doc.pdf")).await.unwrap(), PDF);
    }

    /// The header reader must recognize exactly the metadata blocks that the Markdown parser does.
    #[tokio::test]
    async fn metadata_header_agrees_with_full_parse() {
        // (contents, expected title)
        let cases = [
            ("---\ntitle: a\n---\nbody", Some("a")),
            ("---\ntitle: a\n---", Some("a")),
            ("---\r\ntitle: a\r\n---\r\nbody", Some("a")),
            ("\n\n---\ntitle: a\n---\nbody", Some("a")),
            ("---\ntitle: a\n...\nbody\n---\n", Some("a")),
            ("---  \ntitle: a\n---  \nbody", Some("a")),
            ("---\ntitle: a\n----\nother: b\n", None),
            ("---\ntitle: a\nbody", None),
            ("---\n\ntitle: a\n---\nbody", None),
            ("body\n\n---\ntitle: a\n---\n", None),
            ("----\ntitle: a\n---\n", None),
            ("", None),
        ];
        let title = |metadata: Result<serde_yaml_ng::Value, _>| {
            metadata
                .ok()
                .and_then(|m| Some(m.get("title")?.as_str()?.to_string()))
        };

        for (contents, expected) in cases {
            let dir = TempTree::new(fs_tree! {
                "doc.md" => contents,
            })
            .await
            .unwrap();

            let full = contents.to_markdown(WITH_MILESTONES).metadata();
            assert_eq!(title(full).as_deref(), expected, "full: {contents:?}");

            let header = read_metadata_header(&dir.join("doc.md")).await.unwrap();
            assert_eq!(title(header).as_deref(), expected, "header: {contents:?}");
        }
    }

    // Sidecars

    const PDF_MIME: &str = "application/pdf";
    const DOCX_MIME: &str =
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document";

    #[tokio::test]
    async fn sidecar_has_plain_name_by_default() {
        let dir = TempTree::new(fs_tree! {
            "foo.docx" => b"docx",
            "foo.md" => { sidecar_file("docx", DOCX_MIME, "public", "text") },
        })
        .await
        .unwrap();

        let doc = open_doc(&dir, "foo.docx").await;
        assert_eq!(doc.permissions_required(), &[PUBLIC]);
        assert_eq!(read_text(&doc).await.as_deref(), Some("text"));
    }

    #[tokio::test]
    async fn longer_sidecar_name_is_used_beside_a_note() {
        let dir = TempTree::new(fs_tree! {
            "foo.docx" => b"docx",
            "foo.md" => "my note",
            "foo.docx.md" => { sidecar_file("docx", DOCX_MIME, "public", "text") },
        })
        .await
        .unwrap();

        let doc = open_doc(&dir, "foo.docx").await;
        assert_eq!(read_text(&doc).await.as_deref(), Some("text"));
        let note = open_doc(&dir, "foo.md").await;
        assert_eq!(read_text(&note).await.as_deref(), Some("my note"));
    }

    #[tokio::test]
    async fn sources_with_the_same_stem_have_separate_sidecars() {
        let dir = TempTree::new(fs_tree! {
            "foo.pdf" => PDF,
            "foo.docx" => b"docx",
            "foo.md" => { sidecar_file("pdf", PDF_MIME, "public", "from pdf") },
            "foo.docx.md" => { sidecar_file("docx", DOCX_MIME, "on-device", "from docx") },
        })
        .await
        .unwrap();

        let pdf = open_doc(&dir, "foo.pdf").await;
        assert_eq!(read_text(&pdf).await.as_deref(), Some("from pdf"));
        let docx = open_doc(&dir, "foo.docx").await;
        assert_eq!(docx.permissions_required(), &[ON_DEVICE]);
        assert_eq!(read_text(&docx).await.as_deref(), Some("from docx"));
    }

    #[tokio::test]
    async fn plain_name_wins_if_two_sidecars_claim_a_source() {
        let dir = TempTree::new(fs_tree! {
            "foo.docx" => b"docx",
            "foo.md" => { sidecar_file("docx", DOCX_MIME, "public", "plain") },
            "foo.docx.md" => { sidecar_file("docx", DOCX_MIME, "public", "longer") },
        })
        .await
        .unwrap();

        let doc = open_doc(&dir, "foo.docx").await;
        assert_eq!(read_text(&doc).await.as_deref(), Some("plain"));
    }

    #[tokio::test]
    async fn repeated_extension_does_not_claim_the_wrong_sidecar() {
        let dir = TempTree::new(fs_tree! {
            "foo.docx" => b"docx",
            "foo.docx.docx" => b"docx",
            "foo.docx.md" => { sidecar_file("docx", DOCX_MIME, "public", "text") },
        })
        .await
        .unwrap();

        assert_eq!(
            read_text(&open_doc(&dir, "foo.docx").await)
                .await
                .as_deref(),
            Some("text")
        );
        let other = open_doc(&dir, "foo.docx.docx").await;
        assert_eq!(other.storage, Storage::None);
    }

    #[tokio::test]
    async fn source_without_extension_can_have_a_sidecar() {
        let dir = TempTree::new(fs_tree! {
            "LICENSE" => "MIT",
            "LICENSE.md" => { sidecar_file("''", "application/octet-stream", "public", "text") },
        })
        .await
        .unwrap();

        let doc = open_doc(&dir, "LICENSE").await;
        assert_eq!(read_text(&doc).await.as_deref(), Some("text"));
    }

    #[tokio::test]
    async fn case_of_declared_extension_is_ignored() {
        let dir = TempTree::new(fs_tree! {
            "foo.PDF" => PDF,
            "foo.md" => { sidecar_file("pdf", PDF_MIME, "public", "text") },
        })
        .await
        .unwrap();

        let doc = open_doc(&dir, "foo.PDF").await;
        assert_eq!(doc.permissions_required(), &[PUBLIC]);
    }

    #[tokio::test]
    async fn unreadable_sidecar_is_an_error() {
        let broken_yaml = "---\nrequired_permissions: [unclosed\n---\n".to_string();
        let path_as_extension = sidecar_file("../secret.pdf", PDF_MIME, "public", "");
        let no_text_location =
            sidecar_file("pdf", PDF_MIME, "public", "").replace("text: sidecar\n", "");

        for sidecar in [broken_yaml, path_as_extension, no_text_location] {
            let dir = TempTree::new(fs_tree! {
                "foo.pdf" => PDF,
                "foo.md" => { sidecar.clone() },
            })
            .await
            .unwrap();
            let result = try_open_doc(&dir, "foo.pdf").await;
            assert!(
                matches!(result, Err(AccessLibraryError::InvalidMetadata { .. })),
                "{sidecar}: {result:?}"
            );
        }
    }

    #[tokio::test]
    async fn sidecar_cannot_be_opened_as_document() {
        let dir = TempTree::new(fs_tree! {
            "foo.pdf" => PDF,
            "foo.md" => { sidecar_file("pdf", PDF_MIME, "public", "text") },
        })
        .await
        .unwrap();

        match try_open_doc(&dir, "foo.md").await {
            Err(AccessLibraryError::IsSidecar { source_path, .. }) => {
                assert_eq!(source_path.file_name().unwrap(), "foo.pdf");
            }
            result => panic!("{result:?}"),
        }
    }

    #[tokio::test]
    async fn text_source_can_keep_its_text_in_sidecar() {
        let dir = TempTree::new(fs_tree! {
            "page.html" => "<p>hello</p>",
            "page.md" => "---
sidecar_for: html
text: sidecar
mime: text/html
required_permissions: [public]
---
hello",
        })
        .await
        .unwrap();

        let mut doc = open_doc(&dir, "page.html").await;
        assert_eq!(read_text(&doc).await.as_deref(), Some("hello"));

        let mut text = doc.text_mut().await.unwrap();
        text.parts_mut().next().unwrap().content_mut().push('!');
        doc.save(OnTextConflict::Fail).await.unwrap();
        assert_eq!(read_file(&dir, "page.html").await, "<p>hello</p>");
        assert!(read_file(&dir, "page.md").await.ends_with("\n---\nhello!"));
    }

    #[tokio::test]
    async fn declared_mime_does_not_affect_how_markdown_is_read() {
        let dir = TempTree::new(fs_tree! {
            "doc.md" => { markdown_file("public", "hello").replace("text/markdown", PDF_MIME) },
        })
        .await
        .unwrap();

        let doc = open_doc(&dir, "doc.md").await;
        assert_eq!(doc.permissions_required(), &[PUBLIC]);
        assert_eq!(read_text(&doc).await.as_deref(), Some("hello"));
    }

    #[tokio::test]
    async fn create_uses_longer_sidecar_name_beside_a_note() {
        let dir = TempTree::new(fs_tree! {
            "foo.md" => "my note",
        })
        .await
        .unwrap();

        let doc = create_doc(&dir, "foo.pdf").await.unwrap();
        assert_eq!(read_file(&dir, "foo.md").await, "my note");
        assert_eq!(open_doc(&dir, "foo.pdf").await.metadata(), doc.metadata());
        assert!(dir.join("foo.pdf.md").exists());
    }

    #[tokio::test]
    async fn create_changes_nothing_if_both_sidecar_names_are_taken() {
        let dir = TempTree::new(fs_tree! {
            "foo.md" => "my note",
            "foo.pdf.md" => "another note",
        })
        .await
        .unwrap();

        let err = create_doc(&dir, "foo.pdf").await.unwrap_err();
        assert!(
            matches!(err, AccessLibraryError::SidecarNamesTaken(_)),
            "{err}"
        );
        assert!(!dir.join("foo.pdf").exists());
        assert_eq!(read_file(&dir, "foo.md").await, "my note");
        assert_eq!(read_file(&dir, "foo.pdf.md").await, "another note");
    }

    #[tokio::test]
    async fn existing_document_can_be_given_a_sidecar() {
        let dir = TempTree::new(fs_tree! {
            "foo.pdf" => PDF,
        })
        .await
        .unwrap();
        let mut doc = open_doc(&dir, "foo.pdf").await;

        let result = doc.create_sidecar(TextLocation::Source).await;
        assert!(
            matches!(result, Err(AccessLibraryError::SidecarNotSupported(..))),
            "{result:?}"
        );

        doc.create_sidecar(TextLocation::Sidecar).await.unwrap();
        doc.text_mut().await.unwrap().set_text("text");
        doc.save(OnTextConflict::Fail).await.unwrap();

        let reopened = open_doc(&dir, "foo.pdf").await;
        assert_eq!(reopened.metadata(), doc.metadata());
        assert_eq!(read_text(&reopened).await.as_deref(), Some("text"));
        assert_eq!(fs::read(dir.join("foo.pdf")).await.unwrap(), PDF);
    }

    #[tokio::test]
    async fn markdown_cannot_be_given_a_sidecar() {
        let dir = TempTree::new(fs_tree! {
            "foo.md" => "hello",
        })
        .await
        .unwrap();

        let mut doc = open_doc(&dir, "foo.md").await;
        let result = doc.create_sidecar(TextLocation::Sidecar).await;
        assert!(
            matches!(result, Err(AccessLibraryError::SidecarNotSupported(..))),
            "{result:?}"
        );
        assert!(!dir.join("foo.md.md").exists());
    }

    #[tokio::test]
    async fn save_does_not_overwrite_a_note_that_replaced_the_sidecar() {
        let mut dir = TempTree::new(fs_tree! {
            "foo.txt" => "old",
            "foo.md" => { sidecar_file("txt", "text/plain", "public", "") },
        })
        .await
        .unwrap();
        let mut doc = open_doc(&dir, "foo.txt").await;
        add_part(&mut doc, "extra", "new").await;

        dir.add(fs_tree! {
            "foo.md" => "my note",
        })
        .await
        .unwrap();

        let result = doc.save(OnTextConflict::Fail).await;
        assert!(
            matches!(result, Err(AccessLibraryError::ChangedOnDisk(_))),
            "{result:?}"
        );
        assert_eq!(read_file(&dir, "foo.md").await, "my note");
        assert_eq!(read_file(&dir, "foo.txt").await, "old");
    }

    #[tokio::test]
    async fn save_keeps_notes_in_sidecar_of_text_source() {
        // A link definition is invisible to the Markdown parser, so it is easily lost.
        let notes = "\n[a]: b\n\nmy note\n";
        let dir = TempTree::new(fs_tree! {
            "foo.txt" => "text",
            "foo.md" => { sidecar_file("txt", "text/plain", "public", notes) },
        })
        .await
        .unwrap();

        open_doc(&dir, "foo.txt")
            .await
            .save(OnTextConflict::Fail)
            .await
            .unwrap();
        let saved = read_file(&dir, "foo.md").await;
        assert_eq!(saved.split_once("\n---\n").unwrap().1, notes);
    }

    #[tokio::test]
    async fn discard_removes_only_the_documents_own_files() {
        let dir = TempTree::new(fs_tree! {
            "foo.md" => "my note",
        })
        .await
        .unwrap();

        let doc = create_doc(&dir, "foo.pdf").await.unwrap();
        doc.discard(&[]).await;
        assert!(!dir.join("foo.pdf").exists());
        assert!(!dir.join("foo.pdf.md").exists());
        assert_eq!(read_file(&dir, "foo.md").await, "my note");
    }

    #[tokio::test]
    async fn discard_keeps_a_note_that_replaced_the_sidecar() {
        let mut dir = TempTree::new(fs_tree! {}).await.unwrap();
        let doc = create_doc(&dir, "foo.pdf").await.unwrap();
        dir.add(fs_tree! {
            "foo.md" => "my note",
        })
        .await
        .unwrap();

        doc.discard(&[]).await;
        assert_eq!(read_file(&dir, "foo.md").await, "my note");
    }

    // Saving Markdown without unexpected changes

    /// A Markdown file that was not created by Markhor. The quotes, comment, inline list, blank line
    /// and link definition would all be lost if the file were parsed and written anew.
    const NOTE_WITH_FOREIGN_FRONT_MATTER: &str = "---
title: \"My note\" # quoted
tags: [a, b]
---

[link]: https://example.com

# Heading
";

    /// Opens and saves a document with the given contents. Returns the contents afterwards.
    async fn save_unchanged(contents: &str) -> String {
        let dir = TempTree::new(fs_tree! {
            "doc.md" => contents,
        })
        .await
        .unwrap();
        open_doc(&dir, "doc.md")
            .await
            .save(OnTextConflict::Fail)
            .await
            .unwrap();
        read_file(&dir, "doc.md").await
    }

    /// Replaces the first `from` in the first text part with `to`.
    async fn edit_text(doc: &mut Document, from: &str, to: &str) {
        let mut text = doc.text_mut().await.unwrap();
        let mut part = text.parts_mut().next().unwrap();
        assert!(part.content().contains(from));
        *part.content_mut() = part.content().replacen(from, to, 1);
    }

    #[tokio::test]
    async fn saving_without_changes_keeps_foreign_front_matter() {
        assert_eq!(
            save_unchanged(NOTE_WITH_FOREIGN_FRONT_MATTER).await,
            NOTE_WITH_FOREIGN_FRONT_MATTER
        );
    }

    #[tokio::test]
    async fn saving_without_changes_keeps_broken_front_matter() {
        let contents = "---\ntitle: a: b\n---\ntext\n";
        assert_eq!(save_unchanged(contents).await, contents);
    }

    #[tokio::test]
    async fn saving_without_changes_keeps_formatting_of_own_front_matter() {
        let contents = "---\r\ntags: [a, b] # comment\r\nrequired_permissions: [public]\r\nmime: 'text/markdown'\r\n---\r\n\r\ntext\r\n";
        assert_eq!(save_unchanged(contents).await, contents);
    }

    #[tokio::test]
    async fn saving_without_changes_does_not_add_metadata() {
        let contents = "---\nmime: text/markdown\n---\ntext";
        assert_eq!(save_unchanged(contents).await, contents);
    }

    #[tokio::test]
    async fn saving_without_changes_keeps_formatting_of_sidecar() {
        let sidecar = "---
# scanned on Monday
required_permissions: [public]
text: sidecar
sidecar_for: pdf
mime: application/pdf
---

text
";
        let dir = TempTree::new(fs_tree! {
            "doc.pdf" => PDF,
            "doc.md" => sidecar,
        })
        .await
        .unwrap();
        open_doc(&dir, "doc.pdf")
            .await
            .save(OnTextConflict::Fail)
            .await
            .unwrap();
        assert_eq!(read_file(&dir, "doc.md").await, sidecar);
    }

    #[tokio::test]
    async fn saving_without_changes_keeps_edits_made_elsewhere() {
        let mut dir = TempTree::new(fs_tree! {
            "doc.md" => { markdown_file("public", "old") },
        })
        .await
        .unwrap();
        let mut doc = open_doc(&dir, "doc.md").await;
        doc.text().await.unwrap();

        let edited = markdown_file("on-device", "new");
        dir.add(fs_tree! {
            "doc.md" => { edited.clone() },
        })
        .await
        .unwrap();
        doc.save(OnTextConflict::Fail).await.unwrap();
        assert_eq!(read_file(&dir, "doc.md").await, edited);
    }

    #[tokio::test]
    async fn text_after_front_matter_includes_link_definitions() {
        let dir = TempTree::new(fs_tree! {
            "doc.md" => NOTE_WITH_FOREIGN_FRONT_MATTER,
        })
        .await
        .unwrap();
        let doc = open_doc(&dir, "doc.md").await;
        assert_eq!(
            read_text(&doc).await.as_deref(),
            Some("[link]: https://example.com\n\n# Heading\n")
        );
    }

    #[tokio::test]
    async fn editing_text_keeps_front_matter() {
        for contents in [
            NOTE_WITH_FOREIGN_FRONT_MATTER,
            "---\ntitle: a: b\n---\n\n# Heading\n",
            "---\r\nmime: text/markdown\r\ntags: [a, b]\r\n---\r\n\r\n# Heading\r\n",
        ] {
            let dir = TempTree::new(fs_tree! {
                "doc.md" => contents,
            })
            .await
            .unwrap();
            let mut doc = open_doc(&dir, "doc.md").await;
            edit_text(&mut doc, "# Heading", "# Title").await;
            doc.save(OnTextConflict::Fail).await.unwrap();
            assert_eq!(
                read_file(&dir, "doc.md").await,
                contents.replace("# Heading", "# Title")
            );
        }
    }

    #[tokio::test]
    async fn editing_text_keeps_permissions_tightened_elsewhere() {
        let mut dir = TempTree::new(fs_tree! {
            "doc.md" => { markdown_file("public", "old") },
        })
        .await
        .unwrap();
        let mut doc = open_doc(&dir, "doc.md").await;
        edit_text(&mut doc, "old", "new").await;

        dir.add(fs_tree! {
            "doc.md" => { markdown_file("on-device", "old") },
        })
        .await
        .unwrap();
        doc.save(OnTextConflict::Fail).await.unwrap();
        assert_eq!(
            read_file(&dir, "doc.md").await,
            markdown_file("on-device", "new")
        );
    }

    #[tokio::test]
    async fn changed_metadata_is_updated_in_place() {
        let dir = TempTree::new(fs_tree! {
            "doc.md" => "---
# note to self
mime: text/markdown
required_permissions:
- public

tags: [a, b] # mine
---

text",
        })
        .await
        .unwrap();
        let mut doc = open_doc(&dir, "doc.md").await;
        doc.text().await.unwrap();
        doc.metadata.required_permissions = Some(vec![ON_DEVICE]);
        doc.save(OnTextConflict::Fail).await.unwrap();

        assert_eq!(
            read_file(&dir, "doc.md").await,
            "---
# note to self
mime: text/markdown
required_permissions:
- on-device

tags: [a, b] # mine
---

text"
        );
    }

    #[tokio::test]
    async fn id_from_earlier_versions_is_kept() {
        let contents = "---\nid: 123e4567-e89b-12d3-a456-426614174000\nmime: text/markdown\nrequired_permissions: [public]\n---\ntext";
        let dir = TempTree::new(fs_tree! {
            "doc.md" => contents,
        })
        .await
        .unwrap();
        let mut doc = open_doc(&dir, "doc.md").await;
        assert_eq!(doc.permissions_required(), &[PUBLIC]);

        doc.text().await.unwrap();
        doc.metadata.required_permissions = Some(vec![]);
        doc.save(OnTextConflict::Fail).await.unwrap();
        assert_eq!(
            read_file(&dir, "doc.md").await,
            contents.replace("[public]", "[]")
        );
    }

    #[tokio::test]
    async fn adding_a_text_part_to_own_markdown_can_be_reopened() {
        let dir = TempTree::new(fs_tree! {
            "doc.md" => { markdown_file("public", "one") },
        })
        .await
        .unwrap();
        let mut doc = open_doc(&dir, "doc.md").await;
        add_part(&mut doc, "2", "two").await;
        doc.save(OnTextConflict::Fail).await.unwrap();

        let reopened = open_doc(&dir, "doc.md").await;
        let text = reopened.text().await.unwrap();
        let parts: Vec<_> = text.parts().map(|p| p.content()).collect();
        assert_eq!(parts, ["one", "two"]);
        assert_eq!(reopened.permissions_required(), &[PUBLIC]);
    }

    #[tokio::test]
    async fn saving_keeps_text_before_the_first_part_marker() {
        const TEXT: &str = "---\ndoc_parts: ''\n---\nmy introduction\n\n<milestone unit=\"part\" n=\"1\"/>\none\n<milestone unit=\"part\" n=\"2\"/>\ntwo\n";
        let dir = TempTree::new(fs_tree! {
            "doc.md" => TEXT,
        })
        .await
        .unwrap();
        let mut doc = open_doc(&dir, "doc.md").await;
        let mut text = doc.text_mut().await.unwrap();
        let mut last = text.parts_mut().last().unwrap();
        *last.content_mut() = "changed".to_string();
        doc.save(OnTextConflict::Fail).await.unwrap();
        assert_eq!(
            read_file(&dir, "doc.md").await,
            TEXT.replace("two", "changed")
        );
    }

    #[tokio::test]
    async fn creating_from_markdown_merges_front_matter() {
        let dir = TempTree::new(fs_tree! {}).await.unwrap();
        let collection = Collection::open(&dir).await.unwrap();
        let doc = Document::create(
            collection,
            &dir.join("doc.md"),
            NewSource::Bytes(NOTE_WITH_FOREIGN_FRONT_MATTER.as_bytes()),
            Some(&[PUBLIC]),
        )
        .await
        .unwrap();

        let content = read_file(&dir, "doc.md").await;
        assert!(content.starts_with("---\ntitle: \"My note\" # quoted\ntags: [a, b]\n"));
        assert!(content.ends_with("\n---\n\n[link]: https://example.com\n\n# Heading\n"));
        assert_eq!(content.matches("---\n").count(), 2);

        let reopened = open_doc(&dir, "doc.md").await;
        assert_eq!(reopened.metadata(), doc.metadata());
        assert_eq!(reopened.permissions_required(), &[PUBLIC]);
        assert_eq!(read_text(&reopened).await, read_text(&doc).await);
    }

    #[tokio::test]
    async fn creating_from_markdown_accepts_broken_front_matter() {
        let contents = "---\ntitle: a: b\n---\ntext\n";
        let dir = TempTree::new(fs_tree! {}).await.unwrap();
        let doc = create_with_permissions(&dir, "doc.md", contents, None)
            .await
            .unwrap();
        assert_eq!(read_text(&doc).await.as_deref(), Some("text\n"));
        assert_eq!(read_file(&dir, "doc.md").await, contents);
    }

    #[tokio::test]
    async fn creating_fails_if_permissions_cannot_be_added_to_broken_front_matter() {
        let contents = "---\ntitle: a: b\n---\ntext\n";
        let dir = TempTree::new(fs_tree! {}).await.unwrap();
        let result = create_with_permissions(&dir, "doc.md", contents, Some(&[PUBLIC])).await;
        assert!(
            matches!(result, Err(AccessLibraryError::InvalidMetadata { .. })),
            "{result:?}"
        );
        assert!(!dir.join("doc.md").exists());
    }

    #[tokio::test]
    async fn permissions_can_be_added_to_front_matter_with_only_a_comment() {
        let contents = "---\n# comment\n---\ntext\n";
        let dir = TempTree::new(fs_tree! {}).await.unwrap();
        create_with_permissions(&dir, "doc.md", contents, Some(&[PUBLIC]))
            .await
            .unwrap();
        assert_eq!(
            read_file(&dir, "doc.md").await,
            "---\n# comment\nrequired_permissions:\n- public\n---\ntext\n"
        );
    }

    // Lightweight metadata

    async fn create_with_permissions(
        dir: &TempTree<'_>,
        name: &str,
        contents: &str,
        permissions: Option<&[Permission]>,
    ) -> Result<Document, AccessLibraryError> {
        let folder = Collection::open(dir).await.unwrap().root();
        let source = NewSource::Bytes(contents.as_bytes());
        folder.create_document(name, source, permissions).await
    }

    #[tokio::test]
    async fn permissions_work_without_other_metadata() {
        let dir = TempTree::new(fs_tree! {
            "note.md" => "---\nrequired_permissions: [public]\n---\ntext",
            "page.html" => "<p>hello</p>",
            "page.md" => "---\nsidecar_for: html\ntext: source\nrequired_permissions: [public]\n---\n",
        })
        .await
        .unwrap();

        for name in ["note.md", "page.html"] {
            let doc = open_doc(&dir, name).await;
            assert_eq!(doc.permissions_required(), &[PUBLIC], "{name}");
        }
    }

    #[tokio::test]
    async fn invalid_permissions_are_an_error_without_other_metadata() {
        for permissions in ["[no-such-permission]", "no-such-permission", "{a: b}"] {
            let dir = TempTree::new(fs_tree! {
                "note.md" => { format!("---\ntitle: x\nrequired_permissions: {permissions}\n---\ntext") },
            })
            .await
            .unwrap();
            assert!(
                try_open_doc(&dir, "note.md").await.is_err(),
                "{permissions}"
            );
        }
    }

    #[tokio::test]
    async fn new_text_documents_store_no_metadata_by_default() {
        let dir = TempTree::new(fs_tree! {}).await.unwrap();
        for name in ["note.md", "note.txt"] {
            create_with_permissions(&dir, name, "text", None)
                .await
                .unwrap();
            assert_eq!(read_file(&dir, name).await, "text");
            let doc = open_doc(&dir, name).await;
            assert_eq!(doc.permissions_required(), &[ON_DEVICE]);
        }
        assert!(!dir.join("note.txt.md").exists());
    }

    #[tokio::test]
    async fn new_binary_documents_store_minimal_metadata_by_default() {
        let dir = TempTree::new(fs_tree! {}).await.unwrap();
        create_with_permissions(&dir, "foo.pdf", "%PDF", None)
            .await
            .unwrap();
        assert_eq!(
            read_file(&dir, "foo.md").await,
            "---\nsidecar_for: pdf\ntext: sidecar\n---\n"
        );
    }

    #[tokio::test]
    async fn chosen_permissions_are_stored_even_if_they_match_the_default() {
        let dir = TempTree::new(fs_tree! {}).await.unwrap();
        create_with_permissions(&dir, "note.md", "text", Some(&[ON_DEVICE]))
            .await
            .unwrap();
        assert_eq!(
            read_file(&dir, "note.md").await,
            "---\nrequired_permissions:\n- on-device\n---\ntext"
        );
    }

    #[tokio::test]
    async fn creating_from_markdown_keeps_its_permissions_unless_others_are_chosen() {
        let contents = "---\nrequired_permissions: [public]\n---\ntext";
        let dir = TempTree::new(fs_tree! {}).await.unwrap();

        let doc = create_with_permissions(&dir, "a.md", contents, None)
            .await
            .unwrap();
        assert_eq!(doc.permissions_required(), &[PUBLIC]);
        assert_eq!(read_file(&dir, "a.md").await, contents);

        let doc = create_with_permissions(&dir, "b.md", contents, Some(&[ON_DEVICE]))
            .await
            .unwrap();
        assert_eq!(doc.permissions_required(), &[ON_DEVICE]);
        assert_eq!(
            open_doc(&dir, "b.md").await.permissions_required(),
            &[ON_DEVICE]
        );
    }

    #[tokio::test]
    async fn text_parts_added_to_plain_markdown_can_be_reopened() {
        let dir = TempTree::new(fs_tree! {
            "note.md" => "one",
        })
        .await
        .unwrap();
        let mut doc = open_doc(&dir, "note.md").await;
        add_part(&mut doc, "2", "two").await;
        doc.save(OnTextConflict::Fail).await.unwrap();

        let reopened = open_doc(&dir, "note.md").await;
        let text = reopened.text().await.unwrap();
        let parts: Vec<_> = text.parts().map(|p| p.content()).collect();
        assert_eq!(parts, ["one", "two"]);
    }

    #[tokio::test]
    async fn text_can_be_added_to_empty_file() {
        let dir = TempTree::new(fs_tree! {
            "note.md" => "",
        })
        .await
        .unwrap();
        let mut doc = open_doc(&dir, "note.md").await;
        doc.text_mut().await.unwrap().set_text("text");
        doc.save(OnTextConflict::Fail).await.unwrap();
        assert_eq!(read_file(&dir, "note.md").await, "text");
    }

    #[tokio::test]
    async fn sidecar_with_only_whitespace_has_no_text() {
        let dir = TempTree::new(fs_tree! {
            "foo.pdf" => "%PDF",
            "foo.md" => "---\nsidecar_for: pdf\ntext: sidecar\n---\n  \n\t\n",
        })
        .await
        .unwrap();
        let doc = open_doc(&dir, "foo.pdf").await;
        assert_eq!(doc.text().await.unwrap().parts().count(), 0);
    }

    #[tokio::test]
    async fn unusual_front_matter_does_not_prevent_opening() {
        for yaml in [
            "title: {{title}}",
            "2024: number as key",
            "true: boolean as key",
            "? [a, b]\n: list as key",
            "- just\n- a list",
            "just a string",
            "value: !custom {a: b}",
            "date: 2026-12-28",
            "required_permissions:",
        ] {
            let contents = format!("---\n{yaml}\n---\ntext");
            let dir = TempTree::new(fs_tree! {
                "note.md" => { contents.clone() },
            })
            .await
            .unwrap();
            let mut doc = try_open_doc(&dir, "note.md").await.expect(yaml);
            assert_eq!(doc.permissions_required(), &[ON_DEVICE], "{yaml}");
            doc.save(OnTextConflict::Fail).await.expect(yaml);
            assert_eq!(read_file(&dir, "note.md").await, contents);
        }
    }

    #[tokio::test]
    async fn invalid_mime_and_doc_parts_are_ignored_but_kept_on_disk() {
        for field in ["mime: pdf", "mime: [a, b]", "doc_parts: {a: b}"] {
            let contents = format!("---\n{field}\nrequired_permissions: [public]\n---\ntext");
            let dir = TempTree::new(fs_tree! {
                "note.md" => { contents.clone() },
            })
            .await
            .unwrap();
            let mut doc = try_open_doc(&dir, "note.md").await.expect(field);
            assert_eq!(doc.mime().as_ref(), "text/markdown", "{field}");
            assert_eq!(doc.permissions_required(), &[PUBLIC], "{field}");

            doc.text_mut().await.unwrap();
            doc.metadata.required_permissions = Some(vec![]);
            doc.save(OnTextConflict::Fail).await.expect(field);
            assert_eq!(
                read_file(&dir, "note.md").await,
                contents.replace("[public]", "[]")
            );
        }
    }

    #[tokio::test]
    async fn invalid_doc_parts_are_replaced_when_parts_are_added() {
        let dir = TempTree::new(fs_tree! {
            "note.md" => "---\ndoc_parts: {a: b}\n---\none",
        })
        .await
        .unwrap();
        let mut doc = open_doc(&dir, "note.md").await;
        add_part(&mut doc, "2", "two").await;
        doc.save(OnTextConflict::Fail).await.unwrap();

        let reopened = open_doc(&dir, "note.md").await;
        let text = reopened.text().await.unwrap();
        let parts: Vec<_> = text.parts().map(|p| p.content()).collect();
        assert_eq!(parts, ["one", "two"]);
    }

    // Conflicting changes

    async fn write_file(dir: &TempTree<'_>, name: &str, contents: &str) {
        fs::write(dir.join(name), contents).await.unwrap();
    }

    async fn replace_text(doc: &mut Document, new_text: &str) {
        let mut text = TextData::new();
        text.set_text(new_text.to_string());
        doc.text().await.unwrap();
        doc.text.get_mut().unwrap().current = text;
    }

    #[tokio::test]
    async fn text_changed_on_both_sides_is_only_overwritten_on_request() {
        const SIDECAR: &str = "---\nsidecar_for: pdf\ntext: sidecar\n---\n";
        const TXT_SIDECAR: &str = "---\nsidecar_for: txt\ntext: source\n---\n";
        for (name, text_file, front_matter) in [
            ("plain.md", "plain.md", ""),
            ("note.md", "note.md", "---\ntitle: x\n---\n"),
            ("plain.txt", "plain.txt", ""),
            ("page.txt", "page.txt", ""),
            ("scan.pdf", "scan.md", SIDECAR),
        ] {
            let dir = TempTree::new(fs_tree! {
                "plain.md" => "old",
                "note.md" => "---\ntitle: x\n---\nold",
                "plain.txt" => "old",
                "page.txt" => "old",
                "page.md" => TXT_SIDECAR,
                "scan.pdf" => "%PDF",
                "scan.md" => { format!("{SIDECAR}old") },
            })
            .await
            .unwrap();
            let mut doc = open_doc(&dir, name).await;
            replace_text(&mut doc, "ours").await;
            let theirs = format!("{front_matter}theirs");
            write_file(&dir, text_file, &theirs).await;

            // Failing must not make the next attempt succeed
            for _ in 0..2 {
                let result = doc.save(OnTextConflict::Fail).await;
                assert!(
                    matches!(result, Err(AccessLibraryError::TextConflict(_))),
                    "{name}: {result:?}"
                );
                assert_eq!(read_file(&dir, text_file).await, theirs);
            }

            doc.save(OnTextConflict::Overwrite).await.unwrap();
            assert_eq!(
                read_file(&dir, text_file).await,
                format!("{front_matter}ours")
            );

            // The conflict is resolved
            replace_text(&mut doc, "ours again").await;
            doc.save(OnTextConflict::Fail).await.unwrap();
        }
    }

    #[tokio::test]
    async fn same_text_on_both_sides_is_not_a_conflict() {
        for name in ["note.md", "note.txt"] {
            let dir = TempTree::new(fs_tree! {
                "note.md" => "old",
                "note.txt" => "old",
            })
            .await
            .unwrap();
            let mut doc = open_doc(&dir, name).await;
            replace_text(&mut doc, "new").await;
            write_file(&dir, name, "new").await;
            doc.save(OnTextConflict::Fail).await.unwrap();
        }
    }

    #[tokio::test]
    async fn saving_twice_is_not_a_conflict_if_text_starts_with_blank_lines() {
        let dir = TempTree::new(fs_tree! {
            "note.md" => "---\ntitle: x\n---\nold",
        })
        .await
        .unwrap();
        let mut doc = open_doc(&dir, "note.md").await;
        for text in ["\n\none", "\n\ntwo"] {
            replace_text(&mut doc, text).await;
            doc.save(OnTextConflict::Fail).await.unwrap();
        }
    }

    #[tokio::test]
    async fn text_conflict_is_detected_after_saving_only_metadata() {
        let dir = TempTree::new(fs_tree! {
            "note.md" => "---\nrequired_permissions: [public]\n---\nold",
        })
        .await
        .unwrap();
        let mut doc = open_doc(&dir, "note.md").await;
        doc.text().await.unwrap();
        write_file(
            &dir,
            "note.md",
            "---\nrequired_permissions: [public]\n---\ntheirs",
        )
        .await;

        doc.metadata.required_permissions = Some(vec![]);
        doc.save(OnTextConflict::Fail).await.unwrap();
        assert_eq!(
            read_file(&dir, "note.md").await,
            "---\nrequired_permissions: []\n---\ntheirs"
        );

        replace_text(&mut doc, "ours").await;
        let result = doc.save(OnTextConflict::Fail).await;
        assert!(
            matches!(result, Err(AccessLibraryError::TextConflict(_))),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn metadata_field_changed_on_both_sides_is_never_overwritten() {
        let dir = TempTree::new(fs_tree! {
            "note.md" => "text",
        })
        .await
        .unwrap();
        let mut doc = open_doc(&dir, "note.md").await;
        replace_text(&mut doc, "ours").await;
        doc.metadata.required_permissions = Some(vec![]);
        let theirs = "---\nrequired_permissions: [on-device]\n---\ntext";
        write_file(&dir, "note.md", theirs).await;

        for on_text_conflict in [OnTextConflict::Fail, OnTextConflict::Overwrite] {
            let result = doc.save(on_text_conflict).await;
            assert!(
                matches!(
                    &result,
                    Err(AccessLibraryError::MetadataConflict { field, .. })
                        if field == "required_permissions"
                ),
                "{result:?}"
            );
            assert_eq!(read_file(&dir, "note.md").await, theirs);
        }
    }

    #[tokio::test]
    async fn metadata_conflict_in_sidecar_leaves_source_unchanged() {
        let dir = TempTree::new(fs_tree! {
            "page.txt" => "old",
            "page.md" => "---\nsidecar_for: txt\ntext: source\n---\n",
        })
        .await
        .unwrap();
        let mut doc = open_doc(&dir, "page.txt").await;
        replace_text(&mut doc, "ours").await;
        doc.metadata.required_permissions = Some(vec![]);
        write_file(
            &dir,
            "page.md",
            "---\nsidecar_for: txt\ntext: source\nrequired_permissions: [on-device]\n---\n",
        )
        .await;

        let result = doc.save(OnTextConflict::Overwrite).await;
        assert!(
            matches!(result, Err(AccessLibraryError::MetadataConflict { .. })),
            "{result:?}"
        );
        assert_eq!(read_file(&dir, "page.txt").await, "old");
    }

    #[tokio::test]
    async fn different_changes_on_both_sides_are_kept() {
        let dir = TempTree::new(fs_tree! {
            "note.md" => "---\ntitle: old\nrequired_permissions: [public]\n---\nold",
        })
        .await
        .unwrap();
        let mut doc = open_doc(&dir, "note.md").await;
        replace_text(&mut doc, "ours").await;
        doc.metadata.required_permissions = Some(vec![]);
        write_file(
            &dir,
            "note.md",
            "---\ntitle: theirs\nrequired_permissions: [public]\n---\nold",
        )
        .await;

        doc.save(OnTextConflict::Fail).await.unwrap();
        assert_eq!(
            read_file(&dir, "note.md").await,
            "---\ntitle: theirs\nrequired_permissions: []\n---\nours"
        );
    }

    #[tokio::test]
    async fn saving_text_does_not_restore_deleted_front_matter() {
        let dir = TempTree::new(fs_tree! {
            "note.md" => "---\ntitle: x\n---\nold",
        })
        .await
        .unwrap();
        let mut doc = open_doc(&dir, "note.md").await;
        replace_text(&mut doc, "ours").await;
        write_file(&dir, "note.md", "old").await;

        doc.save(OnTextConflict::Fail).await.unwrap();
        assert_eq!(read_file(&dir, "note.md").await, "ours");
    }

    #[tokio::test]
    async fn overwriting_text_also_overwrites_its_division_into_parts() {
        let dir = TempTree::new(fs_tree! {
            "note.md" => "one",
        })
        .await
        .unwrap();
        let mut ours = open_doc(&dir, "note.md").await;
        replace_text(&mut ours, "ours").await;

        let mut theirs = open_doc(&dir, "note.md").await;
        add_part(&mut theirs, "2", "two").await;
        theirs.save(OnTextConflict::Fail).await.unwrap();

        ours.save(OnTextConflict::Overwrite).await.unwrap();
        assert_eq!(read_file(&dir, "note.md").await, "ours");
    }

    #[tokio::test]
    async fn dividing_the_text_differently_is_a_text_conflict() {
        const TEXT: &str = "<milestone unit=\"page\" n=\"1\" />\none\n";
        for on_disk in ["", "---\ndoc_parts: ''\n---\n"] {
            let dir = TempTree::new(fs_tree! {
                "note.md" => { format!("{on_disk}{TEXT}") },
            })
            .await
            .unwrap();
            let mut doc = open_doc(&dir, "note.md").await;
            replace_text(&mut doc, "ours").await;
            let theirs = format!("---\ndoc_parts: page\n---\n{TEXT}");
            write_file(&dir, "note.md", &theirs).await;

            let result = doc.save(OnTextConflict::Fail).await;
            assert!(
                matches!(result, Err(AccessLibraryError::TextConflict(_))),
                "{result:?}"
            );
            assert_eq!(read_file(&dir, "note.md").await, theirs);
        }
    }

    #[tokio::test]
    async fn doc_parts_stays_as_it_is_if_text_without_markers_changes() {
        for doc_parts in ["''", "page"] {
            let front_matter = format!("---\ndoc_parts: {doc_parts}\n---\n");
            let dir = TempTree::new(fs_tree! {
                "note.md" => { format!("{front_matter}old") },
            })
            .await
            .unwrap();
            let mut doc = open_doc(&dir, "note.md").await;
            replace_text(&mut doc, "new").await;
            doc.save(OnTextConflict::Fail).await.unwrap();
            assert_eq!(
                read_file(&dir, "note.md").await,
                format!("{front_matter}new")
            );
        }
    }

    #[tokio::test]
    async fn deleted_file_is_written_again_in_full() {
        let contents = "---\nrequired_permissions:\n- public\n---\ntext";
        let dir = TempTree::new(fs_tree! {
            "note.md" => contents,
        })
        .await
        .unwrap();
        let mut doc = open_doc(&dir, "note.md").await;
        doc.text().await.unwrap();
        doc.metadata.required_permissions = Some(vec![ON_DEVICE]);
        fs::remove_file(dir.join("note.md")).await.unwrap();

        doc.save(OnTextConflict::Fail).await.unwrap();
        assert_eq!(
            read_file(&dir, "note.md").await,
            contents.replace("public", "on-device")
        );
    }

    // Attachments

    #[tokio::test]
    async fn attachments_directory_is_recorded_in_metadata() {
        let dir = TempTree::new(fs_tree! {
            "note.md" => "---\ntitle: x # comment\n---\ntext",
        })
        .await
        .unwrap();
        let mut doc = open_doc(&dir, "note.md").await;
        let a = doc.write_attachment("a.png", b"a").await.unwrap();
        let b = doc.write_attachment("b.png", b"b").await.unwrap();
        doc.save(OnTextConflict::Fail).await.unwrap();

        assert_eq!(a, Path::new("note_files").join("a.png"));
        assert_eq!(b, Path::new("note_files").join("b.png"));
        assert_eq!(read_file(&dir, "note_files/a.png").await, "a");
        assert_eq!(
            read_file(&dir, "note.md").await,
            "---\ntitle: x # comment\nattachments: note_files\n---\ntext"
        );

        // The same directory is used after reopening
        let mut doc = open_doc(&dir, "note.md").await;
        doc.write_attachment("c.png", b"c").await.unwrap();
        assert_eq!(read_file(&dir, "note_files/c.png").await, "c");
    }

    #[tokio::test]
    async fn attachments_are_never_written_to_an_unclaimed_directory() {
        let dir = TempTree::new(fs_tree! {
            "foo.pdf" => "%PDF",
            "foo.md" => "---\nsidecar_for: pdf\ntext: sidecar\n---\n",
            "foo_files" => {
                "a.png" => "theirs",
            },
        })
        .await
        .unwrap();
        let mut doc = open_doc(&dir, "foo.pdf").await;
        doc.write_attachment("a.png", b"ours").await.unwrap();
        assert_eq!(read_file(&dir, "foo_files/a.png").await, "theirs");
        assert_eq!(read_file(&dir, "foo.pdf_files/a.png").await, "ours");

        // Now both names are taken. The first document was not saved, so neither is claimed.
        let mut doc = open_doc(&dir, "foo.pdf").await;
        let result = doc.write_attachment("a.png", b"ours").await;
        assert!(
            matches!(result, Err(AccessLibraryError::AttachmentNamesTaken(_))),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn attachment_of_copied_note_does_not_overwrite_the_original() {
        const NOTE: &str = "---\nattachments: note_files\n---\ntext";
        let dir = TempTree::new(fs_tree! {
            "note.md" => NOTE,
            "copy.md" => NOTE,
            "note_files" => {
                "a.png" => "original",
            },
        })
        .await
        .unwrap();
        let mut copy = open_doc(&dir, "copy.md").await;
        let result = copy.write_attachment("a.png", b"new").await;
        assert!(
            matches!(result, Err(AccessLibraryError::FileAlreadyExists(_))),
            "{result:?}"
        );
        assert_eq!(read_file(&dir, "note_files/a.png").await, "original");
    }

    #[tokio::test]
    async fn attachments_can_be_in_another_directory_named_in_the_metadata() {
        let dir = TempTree::new(fs_tree! {
            "note.md" => "---\nattachments: attachments/note\n---\ntext",
        })
        .await
        .unwrap();
        let mut doc = open_doc(&dir, "note.md").await;
        doc.write_attachment("a.png", b"a").await.unwrap();
        assert_eq!(read_file(&dir, "attachments/note/a.png").await, "a");
    }

    #[tokio::test]
    async fn attachments_cannot_be_written_outside_of_their_directory() {
        let dir = TempTree::new(fs_tree! {
            "folder" => {
                "note.md" => "---\nattachments: ../elsewhere\n---\ntext",
            },
        })
        .await
        .unwrap();
        let mut doc = open_doc(&dir, "folder/note.md").await;
        for name in ["", "..", "../a.png", "x/../../a.png", "x\\a.png"] {
            let result = doc.write_attachment(name, b"a").await;
            assert!(
                matches!(result, Err(AccessLibraryError::InvalidAttachmentName(_))),
                "{name}: {result:?}"
            );
        }
        doc.write_attachment("a.png", b"a").await.unwrap();
        assert!(!dir.join("elsewhere").exists());
        assert_eq!(read_file(&dir, "folder/note_files/a.png").await, "a");
    }

    #[tokio::test]
    async fn attachment_gives_text_file_a_sidecar() {
        let dir = TempTree::new(fs_tree! {
            "page.txt" => "text",
        })
        .await
        .unwrap();
        let mut doc = open_doc(&dir, "page.txt").await;
        doc.write_attachment("a.png", b"a").await.unwrap();
        doc.save(OnTextConflict::Fail).await.unwrap();
        assert_eq!(read_file(&dir, "page.txt").await, "text");
        assert_eq!(
            read_file(&dir, "page.md").await,
            "---\nsidecar_for: txt\ntext: source\nattachments: page_files\n---\n"
        );
    }

    #[tokio::test]
    async fn discard_removes_attachments_and_their_directory() {
        let dir = TempTree::new(fs_tree! {}).await.unwrap();
        let mut doc = create_doc(&dir, "foo.pdf").await.unwrap();
        let image = doc.write_attachment("img.png", b"img").await.unwrap();
        assert!(dir.join("foo_files/img.png").exists());

        doc.discard(&[image]).await;
        assert!(!dir.join("foo_files").exists());
    }

    #[tokio::test]
    async fn discard_keeps_other_files_in_attachments_directory() {
        let dir = TempTree::new(fs_tree! {}).await.unwrap();
        let mut doc = create_doc(&dir, "foo.pdf").await.unwrap();
        let image = doc.write_attachment("img.png", b"img").await.unwrap();
        write_file(&dir, "foo_files/other.png", "theirs").await;

        doc.discard(&[image]).await;
        assert!(!dir.join("foo_files/img.png").exists());
        assert_eq!(read_file(&dir, "foo_files/other.png").await, "theirs");
    }

    // Moving

    const SCAN_SIDECAR: &str =
        "---\nsidecar_for: pdf\ntext: sidecar\nattachments: scan_files\n---\ntext";

    async fn move_doc(
        dir: &TempTree<'_>,
        from: &str,
        to: &str,
    ) -> Result<Document, AccessLibraryError> {
        let mut doc = open_doc(dir, from).await;
        doc.move_to(to).await?;
        Ok(doc)
    }

    /// The paths of all files, relative to `dir` and sorted.
    fn all_files(dir: &TempTree<'_>) -> Vec<String> {
        fn visit(path: &Path, root: &Path, files: &mut Vec<String>) {
            for entry in std::fs::read_dir(path).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    visit(&path, root, files);
                } else {
                    let rel = path.strip_prefix(root).unwrap();
                    files.push(rel.to_str().unwrap().replace('\\', "/"));
                }
            }
        }
        let root = dir.join("");
        let mut files = Vec::new();
        visit(&root, &root, &mut files);
        files.sort();
        files
    }

    #[tokio::test]
    async fn move_takes_along_sidecar_and_attachments() {
        let dir = TempTree::new(fs_tree! {
            "scan.pdf" => "%PDF",
            "scan.md" => SCAN_SIDECAR,
            "scan_files" => {
                "a.png" => "a",
            },
            "other.md" => "other",
            "folder" => {},
        })
        .await
        .unwrap();
        let doc = move_doc(&dir, "scan.pdf", "folder/scan.pdf").await.unwrap();

        assert_eq!(
            all_files(&dir),
            [
                "folder/scan.md",
                "folder/scan.pdf",
                "folder/scan_files/a.png",
                "other.md"
            ]
        );
        assert_eq!(read_file(&dir, "folder/scan.md").await, SCAN_SIDECAR);
        assert_eq!(doc.path(), Path::new("folder").join("scan.pdf"));
        assert_eq!(read_text(&doc).await.as_deref(), Some("text"));
    }

    #[tokio::test]
    async fn rename_keeps_name_of_attachments_directory() {
        let dir = TempTree::new(fs_tree! {
            "scan.pdf" => "%PDF",
            "scan.md" => SCAN_SIDECAR,
            "scan_files" => {
                "a.png" => "a",
            },
        })
        .await
        .unwrap();
        move_doc(&dir, "scan.pdf", "report.pdf").await.unwrap();

        assert_eq!(
            all_files(&dir),
            ["report.md", "report.pdf", "scan_files/a.png"]
        );
        assert_eq!(read_file(&dir, "report.md").await, SCAN_SIDECAR);
    }

    #[tokio::test]
    async fn move_uses_other_sidecar_name_if_first_is_taken() {
        let dir = TempTree::new(fs_tree! {
            "scan.pdf" => "%PDF",
            "scan.md" => "---\nsidecar_for: pdf\ntext: sidecar\n---\ntext",
            "folder" => {
                "scan.md" => "my note",
            },
        })
        .await
        .unwrap();
        let doc = move_doc(&dir, "scan.pdf", "folder/scan.pdf").await.unwrap();
        assert_eq!(read_file(&dir, "folder/scan.md").await, "my note");
        assert_eq!(read_text(&doc).await.as_deref(), Some("text"));
        assert_eq!(
            all_files(&dir),
            ["folder/scan.md", "folder/scan.pdf", "folder/scan.pdf.md"]
        );
    }

    #[tokio::test]
    async fn move_changes_nothing_if_a_name_is_taken() {
        for taken in ["folder/scan.pdf", "folder/scan_files"] {
            let dir = TempTree::new(fs_tree! {
                "scan.pdf" => "%PDF",
                "scan.md" => SCAN_SIDECAR,
                "scan_files" => {
                    "a.png" => "a",
                },
                "folder" => {},
            })
            .await
            .unwrap();
            write_file(&dir, taken, "theirs").await;
            let before = all_files(&dir);

            let result = move_doc(&dir, "scan.pdf", "folder/scan.pdf").await;
            assert!(
                matches!(result, Err(AccessLibraryError::FileAlreadyExists(_))),
                "{taken}: {result:?}"
            );
            assert_eq!(all_files(&dir), before);
            assert_eq!(read_file(&dir, taken).await, "theirs");
        }
    }

    #[tokio::test]
    async fn move_does_not_adopt_a_leftover_sidecar() {
        let dir = TempTree::new(fs_tree! {
            "scan.pdf" => "%PDF",
            "folder" => {
                "scan.md" => "---\nsidecar_for: pdf\ntext: sidecar\n---\nother text",
            },
        })
        .await
        .unwrap();
        let result = move_doc(&dir, "scan.pdf", "folder/scan.pdf").await;
        assert!(
            matches!(result, Err(AccessLibraryError::FileAlreadyExists(_))),
            "{result:?}"
        );
        assert!(dir.join("scan.pdf").exists());
    }

    #[tokio::test]
    async fn move_is_undone_if_it_fails_halfway() {
        let dir = TempTree::new(fs_tree! {
            "scan.pdf" => "%PDF",
            "scan.md" => SCAN_SIDECAR,
            "scan_files" => {
                "a.png" => "a",
            },
        })
        .await
        .unwrap();
        // The directory cannot be moved into itself, but the two files can
        let result = move_doc(&dir, "scan.pdf", "scan_files/scan.pdf").await;
        assert!(
            matches!(result, Err(AccessLibraryError::Io(_))),
            "{result:?}"
        );
        assert_eq!(all_files(&dir), ["scan.md", "scan.pdf", "scan_files/a.png"]);
    }

    #[tokio::test]
    async fn move_does_not_take_attachments_away_from_another_document() {
        const NOTE: &str = "---\nattachments: note_files\n---\ntext";
        let dir = TempTree::new(fs_tree! {
            "note.md" => NOTE,
            "copy.md" => NOTE,
            "note_files" => {
                "a.png" => "a",
            },
            "folder" => {},
        })
        .await
        .unwrap();
        let result = move_doc(&dir, "copy.md", "folder/copy.md").await;
        assert!(
            matches!(result, Err(AccessLibraryError::AttachmentsShared { .. })),
            "{result:?}"
        );
        // Renaming leaves the directory where it is
        move_doc(&dir, "copy.md", "renamed.md").await.unwrap();
    }

    #[tokio::test]
    async fn move_refuses_to_change_the_extension() {
        let dir = TempTree::new(fs_tree! {
            "note.md" => "text",
        })
        .await
        .unwrap();
        for name in ["note.txt", "note"] {
            let result = move_doc(&dir, "note.md", name).await;
            assert!(
                matches!(result, Err(AccessLibraryError::ExtensionChanged { .. })),
                "{name}: {result:?}"
            );
        }
    }

    // On Windows, the new name appears to be taken by the document itself

    #[cfg(windows)]
    #[tokio::test]
    async fn rename_can_change_only_the_case() {
        for (to, expected) in [
            ("Scan.pdf", ["Scan.md", "Scan.pdf", "scan_files/a.png"]),
            ("scan.PDF", ["scan.PDF", "scan.md", "scan_files/a.png"]),
        ] {
            let dir = TempTree::new(fs_tree! {
                "scan.pdf" => "%PDF",
                "scan.md" => SCAN_SIDECAR,
                "scan_files" => {
                    "a.png" => "a",
                },
            })
            .await
            .unwrap();
            let doc = move_doc(&dir, "scan.pdf", to).await.unwrap();
            assert_eq!(all_files(&dir), expected);
            assert_eq!(doc.path(), Path::new(to));
            assert_eq!(read_text(&doc).await.as_deref(), Some("text"));
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn changing_the_case_keeps_second_sidecar_name() {
        let dir = TempTree::new(fs_tree! {
            "scan.pdf" => "%PDF",
            "scan.md" => "my note",
            "scan.pdf.md" => "---\nsidecar_for: pdf\ntext: sidecar\n---\ntext",
        })
        .await
        .unwrap();
        move_doc(&dir, "scan.pdf", "Scan.pdf").await.unwrap();
        assert_eq!(all_files(&dir), ["Scan.pdf", "Scan.pdf.md", "scan.md"]);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn changing_the_case_keeps_the_cache() {
        let dir = TempTree::new(fs_tree! {
            COLLECTION_CONFIG_DIR => {
                CACHE_DIR => {
                    "note.md" => {
                        "chunks.json" => "cached",
                    },
                },
            },
            "note.md" => "text",
        })
        .await
        .unwrap();
        move_doc(&dir, "note.md", "Note.md").await.unwrap();
        assert_eq!(
            all_files(&dir),
            [
                format!("{COLLECTION_CONFIG_DIR}/{CACHE_DIR}/Note.md/chunks.json"),
                "Note.md".to_string()
            ]
        );
    }

    #[tokio::test]
    async fn move_destination_is_relative_to_the_collection() {
        let dir = TempTree::new(fs_tree! {
            "a" => {
                "b" => {
                    "note.md" => "text",
                },
            },
        })
        .await
        .unwrap();
        let mut doc = open_doc(&dir, "a/b/note.md").await;
        for (to, expected) in [
            ("top.md", "top.md"),
            ("a/b/nested.md", "a/b/nested.md"),
            ("a/b/../up.md", "a/up.md"),
        ] {
            doc.move_to(to).await.unwrap();
            assert_eq!(all_files(&dir), [expected]);
            assert_eq!(doc.path(), expected.split('/').collect::<PathBuf>());
        }
    }

    #[tokio::test]
    async fn move_refuses_to_leave_the_collection() {
        let dir = TempTree::new(fs_tree! {
            "collection" => {
                COLLECTION_CONFIG_DIR => {},
                "note.md" => "text",
            },
            "outside" => {},
        })
        .await
        .unwrap();
        let collection = Collection::open(dir.join("collection")).await.unwrap();
        let mut doc = collection.document("note.md").await.unwrap();
        for to in [
            PathBuf::from("../outside/note.md"),
            dir.join("outside/note.md"),
        ] {
            let result = doc.move_to(&to).await;
            assert!(
                matches!(result, Err(AccessLibraryError::NotInCollection(_))),
                "{to:?}: {result:?}"
            );
        }
        assert_eq!(all_files(&dir), ["collection/note.md"]);
    }

    #[tokio::test]
    async fn move_does_not_create_folders() {
        let dir = TempTree::new(fs_tree! {
            "note.md" => "text",
        })
        .await
        .unwrap();
        let result = move_doc(&dir, "note.md", "typo/note.md").await;
        assert!(
            matches!(result, Err(AccessLibraryError::DirectoryNotFound(_))),
            "{result:?}"
        );
        assert_eq!(all_files(&dir), ["note.md"]);
        assert!(!dir.join("typo").exists());
    }

    #[tokio::test]
    async fn move_does_not_replace_a_folder() {
        let dir = TempTree::new(fs_tree! {
            "LICENSE" => "text",
            "folder" => {},
        })
        .await
        .unwrap();
        let result = move_doc(&dir, "LICENSE", "folder").await;
        assert!(
            matches!(result, Err(AccessLibraryError::FileAlreadyExists(_))),
            "{result:?}"
        );
        assert_eq!(all_files(&dir), ["LICENSE"]);
    }

    #[tokio::test]
    async fn unsaved_changes_are_saved_in_the_new_place() {
        let dir = TempTree::new(fs_tree! {
            "note.md" => "old",
        })
        .await
        .unwrap();
        let mut doc = open_doc(&dir, "note.md").await;
        replace_text(&mut doc, "new").await;
        doc.move_to("renamed.md").await.unwrap();
        assert_eq!(read_file(&dir, "renamed.md").await, "old");
        doc.save(OnTextConflict::Fail).await.unwrap();
        assert_eq!(read_file(&dir, "renamed.md").await, "new");
        assert_eq!(all_files(&dir), ["renamed.md"]);
    }

    #[tokio::test]
    async fn move_takes_along_cache() {
        let dir = TempTree::new(fs_tree! {
            COLLECTION_CONFIG_DIR => {
                CACHE_DIR => {
                    "folder" => {
                        "note.md" => {
                            "stale.json" => "left by an earlier note.md",
                        },
                    },
                },
            },
            "note.md" => "hello world",
            "folder" => {},
        })
        .await
        .unwrap();
        let chunker: Comp<dyn Chunker> = TryIntoComp(FixedSizeChunkerExtension::new(5))
            .try_into()
            .unwrap();
        let mut doc = open_doc(&dir, "note.md").await;
        doc.chunked_text(&chunker).await.unwrap();
        doc.save(OnTextConflict::Fail).await.unwrap();

        doc.move_to("folder/note.md").await.unwrap();
        // Must not write to the old place
        doc.save(OnTextConflict::Fail).await.unwrap();

        let alias = Id::<dyn Chunker>::from(&chunker).lossy_alias();
        assert_eq!(
            all_files(&dir),
            [
                format!("{COLLECTION_CONFIG_DIR}/{CACHE_DIR}/folder/note.md/{alias}.json"),
                "folder/note.md".to_string()
            ]
        );
    }

    #[tokio::test]
    async fn text_that_looks_like_front_matter_stays_text() {
        for text in [
            "---\nPage one\n---\nPage two",
            "---\nrequired_permissions: [x]\n---\ntext",
            "---\nsidecar_for: pdf\n---\ntext",
        ] {
            let dir = TempTree::new(fs_tree! {
                "note.md" => "",
            })
            .await
            .unwrap();
            let collection = Collection::open(dir.join("")).await.unwrap();
            let mut doc = collection.document("note.md").await.unwrap();
            doc.text_mut().await.unwrap().set_text(text);
            doc.save(OnTextConflict::Fail).await.unwrap();

            let mut doc = collection.document("note.md").await.unwrap();
            assert_eq!(read_text(&doc).await.as_deref(), Some(text));
            // It can still be changed
            doc.text_mut().await.unwrap().set_text("new");
            doc.save(OnTextConflict::Fail).await.unwrap();
            let doc = collection.document("note.md").await.unwrap();
            assert_eq!(read_text(&doc).await.as_deref(), Some("new"));
        }
    }

    #[tokio::test]
    async fn parts_of_new_text_file_are_kept() {
        let dir = TempTree::new(fs_tree! {
            "data.csv" => "",
        })
        .await
        .unwrap();
        let collection = Collection::open(dir.join("")).await.unwrap();
        let mut doc = collection.document("data.csv").await.unwrap();
        let parts = [PartBuf::new("s1", "a,b"), PartBuf::new("s2", "c,d")];
        doc.text_mut().await.unwrap().set_parts(parts).unwrap();
        doc.save(OnTextConflict::Fail).await.unwrap();

        let doc = collection.document("data.csv").await.unwrap();
        let text = doc.text().await.unwrap();
        let parts: Vec<_> = text.parts().map(|p| (p.id(), p.content())).collect();
        assert_eq!(parts, [(Some("s1"), "a,b"), (Some("s2"), "c,d")]);
    }

    #[tokio::test]
    async fn undivided_text_file_is_saved_without_sidecar() {
        let dir = TempTree::new(fs_tree! {
            "data.csv" => "a,b",
        })
        .await
        .unwrap();
        let collection = Collection::open(dir.join("")).await.unwrap();
        let mut doc = collection.document("data.csv").await.unwrap();
        doc.text_mut().await.unwrap().set_text("c,d");
        doc.save(OnTextConflict::Fail).await.unwrap();
        assert_eq!(
            fs::read_to_string(dir.join("data.csv")).await.unwrap(),
            "c,d"
        );
        assert!(!dir.join("data.md").exists());
    }

    #[tokio::test]
    async fn text_conflict_creates_no_sidecar() {
        let dir = TempTree::new(fs_tree! {
            "data.csv" => "a,b",
        })
        .await
        .unwrap();
        let collection = Collection::open(dir.join("")).await.unwrap();
        let mut doc = collection.document("data.csv").await.unwrap();
        add_part(&mut doc, "s2", "c,d").await;
        fs::write(dir.join("data.csv"), "theirs").await.unwrap();
        let result = doc.save(OnTextConflict::Fail).await;
        assert!(
            matches!(result, Err(AccessLibraryError::TextConflict(_))),
            "{result:?}"
        );
        assert_eq!(
            fs::read_to_string(dir.join("data.csv")).await.unwrap(),
            "theirs"
        );
        assert!(!dir.join("data.md").exists());
    }

    #[tokio::test]
    async fn moving_does_not_claim_a_directory_for_missing_attachments() {
        let dir = TempTree::new(fs_tree! {
            "note.md" => "---\nattachments: note_files\n---\n",
            "sub" => {
                "note_files" => {
                    "mine.md" => "mine",
                },
            },
        })
        .await
        .unwrap();
        let collection = Collection::open(dir.join("")).await.unwrap();
        let mut doc = collection.document("note.md").await.unwrap();
        let result = doc.move_to("sub/note.md").await;
        assert!(
            matches!(result, Err(AccessLibraryError::FileAlreadyExists(_))),
            "{result:?}"
        );
        assert!(dir.join("note.md").exists());
    }

    #[tokio::test]
    async fn moving_does_not_take_attachments_from_unreadable_documents() {
        const NOTE: &str = "---\nattachments: note_files\n---\n";
        const UNREADABLE: &str =
            "---\nattachments: note_files\nrequired_permissions: [typo]\n---\n";
        const UNREADABLE_SIDECAR: &str = "---\nsidecar_for: pdf\ntext: sidecar\nattachments: note_files\nrequired_permissions: [typo]\n---\n";
        for (name, content) in [("copy.md", UNREADABLE), ("scan.md", UNREADABLE_SIDECAR)] {
            let dir = TempTree::new(fs_tree! {
                "note.md" => NOTE,
                "scan.pdf" => "%PDF",
                "unrelated.md" => "---\nrequired_permissions: [typo]\n---\n",
                "note_files" => {
                    "a.png" => "a",
                },
                "sub" => {},
            })
            .await
            .unwrap();
            fs::write(dir.join(name), content).await.unwrap();
            let collection = Collection::open(dir.join("")).await.unwrap();
            let mut doc = collection.document("note.md").await.unwrap();
            let result = doc.move_to("sub/note.md").await;
            assert!(
                matches!(result, Err(AccessLibraryError::AttachmentsShared { .. })),
                "{name}: {result:?}"
            );

            // The other unreadable document does not matter
            fs::remove_file(dir.join(name)).await.unwrap();
            doc.move_to("sub/note.md").await.unwrap();
            assert!(dir.join("sub/note_files/a.png").exists());
        }
    }
}
