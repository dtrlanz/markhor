use mime::Mime;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    ffi::OsStr,
    path::{Path, PathBuf},
};
use tokio::fs::{self, OpenOptions};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tracing::{debug, info, instrument, trace, warn};
use uuid::Uuid;

use crate::{
    chunking::{Chunker, ChunkerError},
    extension::{Comp, Id},
    library::{
        ATTACHMENTS_DIR, AccessLibraryError, Collection, HashValue, METADATA_EXTENSION, Tag,
        document::{cache::Cache, text::TextData},
    },
    markdown::{ToMarkdown, WITH_MILESTONES},
    permissions::{Permission, Restricted, normalize, permission_by_name},
};

mod cache;
pub mod chunks;
pub mod text;
pub use text::{Part, Text, TextMut};

#[derive(Debug, Clone)]
pub struct Document {
    /// Absolute path to the source file
    pub(crate) absolute_path: PathBuf,

    /// Collection owning this document
    collection: Collection,

    /// Loaded on first use, see [`Self::load_text`]
    text: tokio::sync::OnceCell<TextData>,
    text_source: TextSource,

    /// Must match the file on disk until the text is loaded. Code that modifies the metadata has to
    /// load the text first.
    metadata: DocumentMetadata,
    metadata_hash: std::sync::OnceLock<HashValue>,
    cache: Cache,
}

/// Where the text of a document is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TextSource {
    /// The whole source file.
    SourceFile,
    /// The Markdown source file, excluding any metadata block.
    MarkdownSourceFile,
    /// The metadata file of a binary source, after the metadata block.
    MetadataFile,
    /// The document has no text.
    None,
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

    pub fn id(&self) -> &Uuid {
        &self.metadata.id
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
        Ok(self.text.get_or_try_init(|| self.load_text()).await?.view())
    }

    /// Returns the text for editing, loading it on first use. Fails like [`Self::text`].
    pub async fn text_mut(&mut self) -> Result<TextMut<'_>, AccessLibraryError> {
        self.text().await?;
        let text = self.text.get_mut().expect("text was just loaded");
        Ok(text.view_mut())
    }

    /// Chunks the document text with `chunker` and returns the text with access to its chunks.
    pub async fn chunked_text(
        &mut self,
        chunker: &Comp<dyn Chunker>,
    ) -> Result<Text<'_, &mut cache::ChunkCache>, ChunkDocumentError> {
        let text = self.text.get_or_try_init(|| self.load_text()).await?.view();
        let chunk_cache = self.cache.chunks(chunker.into()).await?;
        Ok(text.with_chunks(chunk_cache, chunker)?)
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
            .view();
        let chunk_cache = self
            .cache
            .loaded_chunks(chunker)
            .ok_or(GetChunkedTextError::CacheNotLoaded)?;
        text.with_loaded_chunks(chunk_cache)
            .ok_or(GetChunkedTextError::CacheOutdated)
    }

    pub fn metadata(&self) -> &DocumentMetadata {
        &self.metadata
    }

    fn metadata_block(&self) -> Result<String, serde_yaml_ng::Error> {
        let yaml = serde_yaml_ng::to_string(&self.metadata)?;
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

    fn read_cache_file<T: DeserializeOwned>(
        &self,
        name: &str,
    ) -> impl Future<Output = Result<Option<T>, AccessLibraryError>> + use<T> {
        let cache_path = self.attachment_path_raw(name);
        // Use async block instead of async fn to avoid capturing lifetime of `&self`
        async move {
            match fs::read_to_string(&cache_path).await {
                Ok(content) => serde_yaml_ng::from_str(&content).map_err(|e| {
                    warn!("Failed to parse cache file: {:?}", cache_path.file_name());
                    AccessLibraryError::MetadataFormat(e)
                }),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    debug!("Cache file not found {:?}", cache_path.file_name());
                    Ok(None)
                }
                Err(e) => {
                    warn!("Failed to read cache file: {:?}", cache_path.file_name());
                    Err(e.into())
                }
            }
        }
    }

    #[instrument(skip(self, data), level = "debug", err)]
    async fn write_cache_file<T: Serialize + ?Sized>(
        &self,
        name: &str,
        data: &T,
    ) -> Result<(), AccessLibraryError> {
        let cache_path = self.attachment_path_raw(name);
        debug!("Writing cache file {:?}", cache_path);
        let content = serde_yaml_ng::to_string(data)?;
        trace!("Serialized content length: {} bytes", content.len());
        // Ensure directory exists
        fs::create_dir_all(cache_path.parent().unwrap()).await?;
        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(cache_path)
            .await?;
        file.write_all(content.as_bytes()).await?;
        trace!("Finished writing cache file");
        Ok(())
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
    /// Markdown keeps its metadata in the source file. Other sources keep it in a sidecar file
    /// next to the source. The returned document's `absolute_path` is the canonical form of `path`.
    pub(crate) async fn create<'a>(
        collection: Collection,
        path: &Path,
        source: NewSource<'a>,
        required_permissions: &[Permission],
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

        let required_permissions = normalize(required_permissions);
        let mut metadata = DocumentMetadata::from_path(&absolute_path, &required_permissions);
        if matches!(source, NewSource::Empty) && !metadata.source_is_text() {
            return Err(AccessLibraryError::SourceRequired(absolute_path));
        }
        if let NewSource::CopyFrom(from) = &source
            && !fs::try_exists(from).await?
        {
            return Err(AccessLibraryError::FileNotFound(from.clone()));
        }
        metadata.metadata_location = if metadata.source_is_markdown() {
            MetadataLocation::SourceFile
        } else {
            MetadataLocation::MetadataFile
        };

        let sidecar = absolute_path.with_added_extension(METADATA_EXTENSION);
        if fs::try_exists(&sidecar).await? {
            return Err(AccessLibraryError::FileAlreadyExists(sidecar));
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

        let cache = Cache::new(&absolute_path, &collection).await;
        let text_source = if metadata.source_is_markdown() {
            TextSource::MarkdownSourceFile
        } else if metadata.source_is_text() {
            TextSource::SourceFile
        } else {
            TextSource::MetadataFile
        };

        let mut doc = Self {
            absolute_path,
            collection,
            text: TextData::new().into(),
            text_source,
            metadata,
            metadata_hash: Default::default(),
            cache,
        };
        let result = match written {
            Ok(()) => doc.finish_create().await,
            Err(e) => Err(e.into()),
        };
        if let Err(e) = result {
            // Remove only what this call created.
            let _ = fs::remove_file(&doc.absolute_path).await;
            let _ = fs::remove_file(&sidecar).await;
            return Err(e);
        }
        Ok(doc)
    }

    /// Loads the text of a newly written text source and saves the document's metadata.
    async fn finish_create(&mut self) -> Result<(), AccessLibraryError> {
        if self.metadata.source_is_text() {
            let content = fs::read_to_string(&self.absolute_path).await?;
            if !content.is_empty() {
                self.text.get_mut().unwrap().import(Some(&content), None);
            }
        }
        self.save().await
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

        let (metadata, text_source) = resolve_metadata(&absolute_path, &collection).await?;
        let cache = Cache::new(&absolute_path, &collection).await;

        Ok(Document {
            absolute_path,
            collection,
            text: Default::default(),
            text_source,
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
    async fn load_text(&self) -> Result<TextData, AccessLibraryError> {
        let content = match self.text_source {
            TextSource::SourceFile => Some(fs::read_to_string(&self.absolute_path).await?),
            TextSource::MarkdownSourceFile => Some(read_markdown_text(&self.absolute_path).await?),
            TextSource::MetadataFile => Some(read_markdown_text(&self.metadata_path()).await?)
                .filter(|text| !text.trim_start().is_empty()),
            TextSource::None => None,
        };

        // Check the metadata after reading the text, not before. This way, if permissions are
        // tightened before restricted text is written, that text is never returned.
        let (mut metadata, text_source) =
            resolve_metadata(&self.absolute_path, &self.collection).await?;
        if metadata.metadata_location == MetadataLocation::None
            && self.metadata.metadata_location == MetadataLocation::None
        {
            // Without stored metadata, the ID is generated anew each time.
            metadata.id = self.metadata.id;
        }
        if metadata != self.metadata || text_source != self.text_source {
            return Err(AccessLibraryError::ChangedOnDisk(
                self.absolute_path.clone(),
            ));
        }

        let mut text = TextData::new();
        text.import(content.as_deref(), self.metadata.doc_parts.as_deref());
        Ok(text)
    }

    #[instrument(skip(self), fields(doc_path = %self.path().display()), err)]
    pub async fn save(&mut self) -> Result<(), AccessLibraryError> {
        info!("Saving document {:?}", self.absolute_path);
        // Text that was never accessed is loaded here. This must happen before anything is written,
        // so that a failure cannot overwrite the stored text.
        let mut doc_parts = self.metadata.doc_parts.clone();
        let text_export = self.text().await?.export(&mut doc_parts);
        self.metadata.doc_parts = doc_parts;
        // Save text and metadata to appropriate location
        match self.metadata.metadata_location {
            MetadataLocation::SourceFile => {
                if !self.metadata.source_is_markdown() {
                    return Err(AccessLibraryError::MetadataLocation(
                        self.metadata.metadata_location,
                        "Cannot save metadata in source file that is not markdown".into(),
                    ));
                }
                // Save both in source file
                debug!(
                    "Saving text and metadata in source file for document {:?}",
                    self.absolute_path
                );
                let mut output = self.metadata_block()?;
                output.push_str(&text_export.unwrap_or_default());
                fs::write(&self.absolute_path, output).await?;
            }
            MetadataLocation::MetadataFile => {
                if self.metadata.source_is_text() {
                    // Save to separate files
                    debug!(
                        "Saving text in source file and metadata in metadata file for document {:?}",
                        self.absolute_path
                    );
                    fs::write(&self.absolute_path, text_export.unwrap_or_default()).await?;
                    trace!("Metadata file path: {:?}", self.metadata_path());
                    fs::write(&self.metadata_path(), self.metadata_block()?).await?;
                } else {
                    // Source is not a text file. Save text in metadata file.
                    debug!(
                        "Saving text and metadata in metadata file for document {:?}",
                        self.absolute_path
                    );
                    let mut content = self.metadata_block()?;
                    content.push_str(&text_export.unwrap_or_default());
                    fs::write(&self.metadata_path(), content).await?;
                }
            }
            MetadataLocation::None => {
                if self.metadata.required_permissions != self.collection.default_permissions() {
                    // Permissions are inferred from the collection default on load, so they cannot
                    // be stored without a metadata location. Fail before anything is written.
                    return Err(AccessLibraryError::MetadataLocation(
                        MetadataLocation::None,
                        "Cannot save required_permissions that differ from the collection default without a metadata location".into(),
                    ));
                }
                if let Some(text) = text_export {
                    if self.metadata.source_is_text() {
                        debug!(
                            "Saving text in source file for document {:?}",
                            self.absolute_path
                        );
                        fs::write(&self.absolute_path, text).await?;
                    } else {
                        warn!(
                            "Text will not be saved for document {:?} because metadata_location is None and source is not a text file.",
                            self.absolute_path
                        );
                    }
                }
                if !self
                    .metadata
                    .inferrable(&self.absolute_path, self.collection.default_permissions())
                {
                    warn!(
                        "Metadata will not be saved for document {:?} because metadata_location is None.",
                        self.absolute_path
                    );
                }
            }
            MetadataLocation::Unknown => {
                return Err(AccessLibraryError::MetadataLocation(
                    MetadataLocation::Unknown,
                    "Invalid when saving".into(),
                ));
            }
        }

        self.cache.save().await?;
        Ok(())
    }

    fn metadata_path(&self) -> PathBuf {
        self.absolute_path.with_added_extension(METADATA_EXTENSION)
    }

    fn attachment_path_raw(&self, name: &str) -> PathBuf {
        //     .../collection/doc.md
        self.absolute_path
            // .../collection/attachments
            .with_file_name(ATTACHMENTS_DIR)
            // .../collection/attachments/doc.md
            .join(self.absolute_path.file_name().unwrap())
            // .../collection/attachments/doc.md/attachment_name
            .join(name)
    }

    fn attachment_path_escaped(&self, name: &str) -> PathBuf {
        assert_ne!(name, "", "Attachment name cannot be empty");
        let mut path = self.attachment_path_raw(name);
        let file_name = path.file_name().unwrap().to_str().unwrap();
        // Leading dots are reserved for cache files
        if file_name.starts_with(".") {
            // Escape with additional dot
            path.set_file_name(format!(".{}", file_name));
        }
        path
    }

    /// Writes `data` as an attachment of this document. Returns the attachment's path relative to
    /// the directory containing the document.
    pub async fn write_attachment(
        &self,
        name: &str,
        data: &[u8],
    ) -> Result<PathBuf, AccessLibraryError> {
        let path = self.attachment_path_escaped(name);
        fs::create_dir_all(path.parent().unwrap()).await?;
        fs::write(&path, data).await?;
        let dir = self.absolute_path.parent().unwrap();
        Ok(path.strip_prefix(dir).unwrap().to_path_buf())
    }

    /// Removes the document, its metadata file, and the given attachments, as left by a failed
    /// import. Directories are removed only when empty, so unrelated files are never deleted.
    ///
    /// `attachments` are paths relative to the directory containing the document, as returned by
    /// [`write_attachment`](Self::write_attachment).
    pub async fn discard(&self, attachments: &[PathBuf]) {
        let dir = self.absolute_path.parent().unwrap();
        for rel in attachments {
            let path = dir.join(rel);
            let _ = fs::remove_file(&path).await;
            if let Some(parent) = path.parent() {
                let _ = fs::remove_dir(parent).await;
            }
        }
        let _ = fs::remove_dir(dir.join(ATTACHMENTS_DIR)).await;
        let _ = fs::remove_file(&self.absolute_path).await;
        let _ = fs::remove_file(self.absolute_path.with_added_extension(METADATA_EXTENSION)).await;
    }

    fn attachment_name(&self, path: &Path) -> Option<String> {
        let mut file_name = path
            .strip_prefix(self.attachment_path_raw(""))
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();

        if !file_name.starts_with("..") {
            file_name.remove(0); // Unescape leading dot
            Some(file_name)
        } else if file_name.starts_with(".") {
            None // Cache file, not an attachment
        } else {
            Some(file_name)
        }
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
        &self.metadata.required_permissions
    }
}

/// Finds the metadata of the document at `path`, and where its text is stored. The text itself is
/// not read.
///
/// Metadata is taken from the metadata file if there is one, then from the source file if that is
/// Markdown. Failing that, it is inferred from the path and the collection.
async fn resolve_metadata(
    path: &Path,
    collection: &Collection,
) -> Result<(DocumentMetadata, TextSource), AccessLibraryError> {
    let default_permissions = collection.default_permissions();

    let metadata_path = path.with_added_extension(METADATA_EXTENSION);
    match read_metadata_header::<DocumentMetadataFile>(&metadata_path).await {
        Ok(Ok(file)) if file.metadata_location == MetadataLocation::MetadataFile => {
            debug!("Loaded metadata from metadata file {:?}", metadata_path);
            let metadata = file.into_metadata(default_permissions, &metadata_path)?;
            let text_source = if metadata.source_is_text() {
                TextSource::SourceFile
            } else {
                TextSource::MetadataFile
            };
            return Ok((metadata, text_source));
        }
        Ok(Ok(_)) => {
            warn!(
                "{:?} appears to be a metadata file and contains valid metadata, but does not declare metadata location as `metadata_location: metadata-file`; treating it as an independent file unrelated to {:?}",
                metadata_path, path
            );
        }
        Ok(Err(e)) => {
            warn!(
                "{:?} does not contain valid metadata ({}); treating it as an independent file unrelated to {:?}",
                metadata_path, e, path
            );
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            debug!(
                "Metadata file not found for document {:?}, trying source file",
                path
            );
        }
        Err(e) => return Err(e.into()),
    }

    let mut inferred = DocumentMetadata::from_path(path, default_permissions);
    inferred.metadata_location = MetadataLocation::None;

    if inferred.source_is_markdown() {
        let metadata = match read_metadata_header::<DocumentMetadataFile>(path).await? {
            Ok(file) => file.into_metadata(default_permissions, path)?,
            Err(e) => {
                // Not an error. Metadata blocks are not required.
                debug!("Could not read metadata from source file {:?}: {}", path, e);
                inferred
            }
        };
        return Ok((metadata, TextSource::MarkdownSourceFile));
    }

    let text_source = if inferred.source_is_text() {
        TextSource::SourceFile
    } else {
        TextSource::None
    };
    Ok((inferred, text_source))
}

/// Reads a Markdown file, leaving out its metadata block.
async fn read_markdown_text(path: &Path) -> Result<String, std::io::Error> {
    let content = fs::read_to_string(path).await?;
    let markdown = content.to_markdown(WITH_MILESTONES);
    Ok(markdown.skip_metadata().as_ref().to_string())
}

/// Reads the metadata block at the start of a Markdown file without reading the text after it.
///
/// This only looks for the end of the block. The Markdown parser decides whether the block is valid,
/// and it is given the whole file if it rejects the part read so far. Otherwise, a disagreement
/// between the two could cause the permissions in the block to be missed.
async fn read_metadata_header<T: DeserializeOwned>(
    path: &Path,
) -> Result<Result<T, serde_yaml_ng::Error>, std::io::Error> {
    let mut reader = BufReader::new(fs::File::open(path).await?);
    let mut content = String::new();
    let mut in_block = false;
    loop {
        let line_start = content.len();
        if reader.read_line(&mut content).await? == 0 {
            // End of file
            return Ok(content.to_markdown(WITH_MILESTONES).metadata());
        }
        let line = &content[line_start..];

        if in_block {
            let line = line.trim_end_matches(['\r', '\n']).trim_end_matches(' ');
            if line == "---" || line == "..." {
                break;
            }
        } else if line.trim_start_matches('\u{feff}').starts_with("---") {
            in_block = true;
        } else if !line.trim().is_empty() {
            // The text starts here, so there is no metadata block.
            return Ok(content.to_markdown(WITH_MILESTONES).metadata());
        }
    }

    if let Ok(metadata) = content.to_markdown(WITH_MILESTONES).metadata() {
        return Ok(Ok(metadata));
    }
    reader.read_to_string(&mut content).await?;
    Ok(content.to_markdown(WITH_MILESTONES).metadata())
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MetadataLocation {
    SourceFile,
    MetadataFile,
    None,
    Unknown, // Used temporarily when opening a document, then replaced with
             // the actual location
}

impl Default for MetadataLocation {
    fn default() -> Self {
        // Default is not `Unknown` because when you're deserializing metadata, you know where it
        // is stored. Using `SourceFile` as default has the advantage that you can shave 1 line
        // off metadata blocks in source files (since default values do not need to be serialized).
        // The assumption is that in most cases, you'd rather have the source file slightly less
        // cluttered than the metadata file.
        MetadataLocation::SourceFile
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DocumentMetadata {
    pub id: Uuid,
    #[serde(with = "mime_serde")]
    pub mime: Mime,
    // #[serde(default)] #[serde(skip_serializing_if = "is_default")]
    // pub text_location: TextLocation,
    #[serde(default)]
    #[serde(skip_serializing_if = "is_default")]
    pub metadata_location: MetadataLocation,
    #[serde(default)]
    #[serde(skip_serializing_if = "is_default")]
    pub doc_parts: Option<String>,
    #[serde(with = "permission_names")]
    pub required_permissions: Vec<Permission>,
    #[serde(flatten)]
    other_fields: serde_yaml_ng::Mapping,
}

impl DocumentMetadata {
    pub fn new(mime: Mime, required_permissions: &[Permission]) -> Self {
        Self {
            id: Uuid::new_v4(),
            mime,
            // text_location: Default::default(),
            metadata_location: MetadataLocation::Unknown,
            doc_parts: Default::default(),
            required_permissions: required_permissions.to_vec(),
            other_fields: Default::default(),
        }
    }

    pub fn from_path(path: &Path, required_permissions: &[Permission]) -> Self {
        let mime = mime_guess2::from_path(path).first_or_octet_stream();
        Self::new(mime, required_permissions)
    }

    pub fn source_is_text(&self) -> bool {
        self.mime.type_() == mime::TEXT
            || self.mime.suffix() == Some(mime::JSON)
            || self.mime.suffix() == Some(mime::XML)
    }

    pub fn source_is_markdown(&self) -> bool {
        self.mime.type_() == mime::TEXT && self.mime.subtype() == "markdown"
    }

    /// Checks if the document metadata that could be inferred correctly.
    ///
    /// Tests whether the metadata that would be inferred given the provided path and default
    /// permissions (e.g., when creating a new document) matches the existing metadata. The document
    /// ID is ignored since this can never be inferred.
    ///
    /// This method is useful when testing whether metadata needs to be saved to avoid data loss.
    pub fn inferrable(&self, path: &Path, default_permissions: &[Permission]) -> bool {
        let mut inferred = Self::from_path(path, default_permissions);
        inferred.id = self.id; // ID should not affect inferrability
        inferred == *self
    }
}

/// On-disk form of [`DocumentMetadata`], used when reading.
///
/// `required_permissions` is optional here so that metadata written before the attribute existed
/// can be recognized and given the collection default. Such metadata must never load as unrestricted.
#[derive(Deserialize)]
struct DocumentMetadataFile {
    id: Uuid,
    #[serde(with = "mime_serde")]
    mime: Mime,
    #[serde(default)]
    metadata_location: MetadataLocation,
    #[serde(default)]
    doc_parts: Option<String>,
    #[serde(default)]
    required_permissions: Option<Vec<String>>,
    #[serde(flatten)]
    other_fields: serde_yaml_ng::Mapping,
}

impl DocumentMetadataFile {
    /// Resolves the stored permission names. An unknown name is an error, never dropped, since
    /// dropping a restriction would make the document more accessible than intended.
    fn into_metadata(
        self,
        default_permissions: &[Permission],
        origin: &Path,
    ) -> Result<DocumentMetadata, AccessLibraryError> {
        let required_permissions = match self.required_permissions {
            Some(names) => names
                .iter()
                .map(|name| {
                    permission_by_name(name).ok_or_else(|| AccessLibraryError::UnknownPermission {
                        name: name.clone(),
                        path: origin.to_path_buf(),
                    })
                })
                .collect::<Result<Vec<_>, _>>()?,
            None => {
                warn!(
                    "Metadata for {:?} has no `required_permissions`; using the collection default. Saving the document will record it.",
                    origin
                );
                default_permissions.to_vec()
            }
        };
        Ok(DocumentMetadata {
            id: self.id,
            mime: self.mime,
            metadata_location: self.metadata_location,
            doc_parts: self.doc_parts,
            required_permissions,
            other_fields: self.other_fields,
        })
    }
}

mod mime_serde {
    use super::*;
    use serde::{Deserializer, Serializer};

    pub fn serialize<S>(mime: &Mime, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(mime.as_ref())
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Mime, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        s.parse::<Mime>().map_err(serde::de::Error::custom)
    }
}

/// Serde helpers for permission lists. Permissions are stored by name and resolved only here, so
/// `Permission` itself has no serde impls for other crates to depend on.
mod permission_names {
    use super::*;
    use serde::Serializer;

    pub fn serialize<S: Serializer>(
        permissions: &[Permission],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(permissions.iter().map(Permission::name))
    }
}

fn is_default<T: Default + PartialEq>(value: &T) -> bool {
    value == &T::default()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub(crate) struct ExtensionCache {
    #[serde(default)]
    #[serde(skip_serializing_if = "is_default")]
    hash: Option<HashValue>,
    #[serde(default)]
    #[serde(skip_serializing_if = "is_default")]
    data: serde_yaml_ng::Value,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extension::TryIntoComp;
    use crate::library::document::text::PartData;
    use crate::library::fs_test_utils::{TempTree, fs_tree};
    use crate::permissions::{ON_DEVICE, PUBLIC};
    use crate::{chunking::test_chunker::FixedSizeChunkerExtension, embedding::Embedding};

    #[tokio::test]
    async fn document_open() {
        let metadata: DocumentMetadata =
            DocumentMetadata::new("text/markdown".parse().unwrap(), &[]);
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
        assert_eq!(doc.metadata.id, metadata.id);
        assert_eq!(
            doc.text().await.unwrap().export(&mut None).as_deref(),
            Some("foo")
        );
    }

    #[tokio::test]
    async fn iter_chunks() {
        let dir = TempTree::new(fs_tree! {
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
        doc.save().await.unwrap();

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

        doc.text_mut().await.unwrap().push_part("extra", " more");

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
            "doc.md" => "hello world",
        })
        .await
        .unwrap();
        let chunker: Comp<dyn Chunker> = TryIntoComp(FixedSizeChunkerExtension::new(5))
            .try_into()
            .unwrap();
        // Corrupt the chunk cache file that the chunker would load from
        let cache_dir = dir.join(ATTACHMENTS_DIR).join("doc.md");
        std::fs::create_dir_all(&cache_dir).unwrap();
        let alias = crate::extension::Id::<dyn Chunker>::from(&chunker).lossy_alias();
        std::fs::write(cache_dir.join(format!(".{alias}.json")), "not json").unwrap();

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
        doc.metadata.metadata_location = MetadataLocation::SourceFile;
        // Set text
        doc.text
            .get_mut()
            .unwrap()
            .import(Some("Hello world"), None);

        // Save
        doc.save().await.unwrap();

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
    async fn save_text_in_source_metadata_in_metadata_file() {
        let dir = TempTree::new(fs_tree! {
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
        doc.metadata.metadata_location = MetadataLocation::MetadataFile;
        // Set text
        doc.text
            .get_mut()
            .unwrap()
            .import(Some("Hello world"), None);

        // Save
        doc.save().await.unwrap();

        // Check source file has text
        let source_content = fs::read_to_string(&dir.join("doc.md")).await.unwrap();
        assert_eq!(source_content, "Hello world");

        // Check metadata file
        let metadata_content =
            fs::read_to_string(&dir.join(format!("doc.md.{}", METADATA_EXTENSION)))
                .await
                .unwrap();
        let expected_metadata = serde_yaml_ng::to_string(&doc.metadata).unwrap();
        assert_eq!(metadata_content, format!("---\n{}---\n", expected_metadata));
    }

    #[tokio::test]
    #[test_log::test]
    async fn save_both_in_metadata_file() {
        let dir = TempTree::new(fs_tree! {
            "doc.pdf" => "",
        })
        .await
        .unwrap();
        let collection = Collection::open(&dir).await.unwrap();
        let mut doc = Document::open(collection.clone(), &dir.join("doc.pdf"))
            .await
            .unwrap();

        // Metadata may only be changed once the text is loaded
        doc.text().await.unwrap();
        // Set locations
        doc.metadata.metadata_location = MetadataLocation::MetadataFile;
        // Set text
        doc.text
            .get_mut()
            .unwrap()
            .import(Some("Hello world"), None);

        // Save
        doc.save().await.unwrap();

        // Check source file is empty or unchanged
        let source_content = fs::read_to_string(&dir.join("doc.pdf")).await.unwrap();
        assert_eq!(source_content, "");

        // Check metadata file has both
        let metadata_content =
            fs::read_to_string(&dir.join(format!("doc.pdf.{}", METADATA_EXTENSION)))
                .await
                .unwrap();
        let expected_metadata = serde_yaml_ng::to_string(&doc.metadata).unwrap();
        assert_eq!(
            metadata_content,
            format!("---\n{}---\nHello world", expected_metadata)
        );
    }

    #[tokio::test]
    #[test_log::test]
    async fn save_chunk_cache() {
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
        let id = Id::<dyn Chunker>::from(&chunker);
        doc.chunked_text(&chunker).await.unwrap();

        doc.save().await.unwrap();

        let attachments = dir.join(ATTACHMENTS_DIR).join("doc.md");
        let saved: cache::ChunkCache = serde_json::from_slice(
            &fs::read(attachments.join(format!(".{}.json", id.lossy_alias())))
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(saved.is_for(&id));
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
        doc.metadata.metadata_location = MetadataLocation::SourceFile;

        // Set metadata to have multiple text parts
        doc.metadata.doc_parts = Some("not-none".to_string());
        // Set text parts
        let text: TextData = vec![
            PartData::new("part1", "Hello"),
            PartData::new("part2", "world"),
        ]
        .into_iter()
        .collect();
        doc.text = text.into();

        // Save
        doc.save().await.unwrap();

        // Check metadata file has both text parts
        let file_content = fs::read_to_string(&dir.join("doc.md")).await.unwrap();
        let expected_metadata = serde_yaml_ng::to_string(&doc.metadata).unwrap();
        assert_eq!(
            file_content,
            format!(
                "---\n{}---\n<milestone unit=\"part\" n=\"part1\" />\nHello\n<milestone unit=\"part\" n=\"part2\" />\nworld\n",
                expected_metadata
            )
        );
    }

    // The following 8 tests cover the different constellations of original content (UTF-8 or
    // binary), text content (UTF-8, if any) and metadata (YAML, if any) that the current
    // implementation is designed to support. The possibilities may be grouped by source
    // content as follows:
    //
    // ## Source is Markdown
    // - no binary content
    // - text is always in source file
    // - metadata may be in source file, in separate metadata file, or missing
    //
    // ## Source is UTF-8 but not Markdown (e.g., CSV)
    // - no binary content
    // - text is always in source file
    // - metadata may be in separate metadata file or missing (metadata in source file is not
    //   supported for non-Markdown files)
    //
    // ## Source is binary (or not guaranteed to be UTF-8)
    // - source file contains binary content, no text content
    // - text (e.g., OCRed or transcribed) may be in separate metadata file or missing
    // - metadata may be in separate metadata file or missing; if metadata file exists, it must
    //   contain metadata and not text only
    //
    // Across all constellations, the implementation should infer which elements exist and where
    // they are located, even if metadata does not specify these details.
    //
    // Moreover, the implementation should not modify files unexpectedly. Metadata files should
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
        doc.save().await.unwrap();

        // File(s) must be unchanged
        let content = fs::read_to_string(&dir.join("doc.md")).await.unwrap();
        assert_eq!(content, "hello world");
        let metadata_path = dir.join(format!("doc.md.{}", METADATA_EXTENSION));
        assert_eq!(fs::try_exists(metadata_path).await.unwrap(), false);
    }

    #[tokio::test]
    #[test_log::test]
    async fn markdown_with_integrated_metadata() {
        let dir = TempTree::new(fs_tree! {
            "doc.md" => "---\nid: 123e4567-e89b-12d3-a456-426614174000\nmime: text/markdown\nrequired_permissions: []\n---\nhello world",
        }).await.unwrap();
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
        assert_eq!(
            doc.metadata.id,
            Uuid::parse_str("123e4567-e89b-12d3-a456-426614174000").unwrap()
        );

        // Save document
        doc.save().await.unwrap();

        // File(s) must be unchanged
        let content = fs::read_to_string(&dir.join("doc.md")).await.unwrap();
        assert_eq!(
            content,
            "---\nid: 123e4567-e89b-12d3-a456-426614174000\nmime: text/markdown\nrequired_permissions: []\n---\nhello world"
        );
    }

    #[tokio::test]
    #[test_log::test]
    async fn markdown_with_separate_metadata_file() {
        let dir = TempTree::new(fs_tree! {
            "doc.md" => "hello world",
            format!("doc.md.{}", METADATA_EXTENSION) => "---\nid: 123e4567-e89b-12d3-a456-426614174000\nmime: text/markdown\nmetadata_location: metadata-file\nrequired_permissions: []\n---\n",
        }).await.unwrap();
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
        assert_eq!(
            doc.metadata.id,
            Uuid::parse_str("123e4567-e89b-12d3-a456-426614174000").unwrap()
        );

        // Save document
        doc.save().await.unwrap();

        // File(s) must be unchanged
        let content = fs::read_to_string(&dir.join("doc.md")).await.unwrap();
        assert_eq!(content, "hello world");
        let metadata = fs::read_to_string(&dir.join(format!("doc.md.{}", METADATA_EXTENSION)))
            .await
            .unwrap();
        assert_eq!(
            metadata,
            "---\nid: 123e4567-e89b-12d3-a456-426614174000\nmime: text/markdown\nmetadata_location: metadata-file\nrequired_permissions: []\n---\n"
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
        doc.save().await.unwrap();

        // File(s) must be unchanged
        let content = fs::read_to_string(&dir.join("doc.csv")).await.unwrap();
        assert_eq!(content, "a,b,c\n1,2,3");
        let metadata_path = dir.join(format!("doc.csv.{}", METADATA_EXTENSION));
        assert_eq!(fs::try_exists(metadata_path).await.unwrap(), false);
    }

    #[tokio::test]
    #[test_log::test]
    async fn csv_with_separate_metadata_file() {
        let dir = TempTree::new(fs_tree! {
            "doc.csv" => "a,b,c\n1,2,3",
            format!("doc.csv.{}", METADATA_EXTENSION) => "---\nid: 123e4567-e89b-12d3-a456-426614174000\nmime: text/csv\nmetadata_location: metadata-file\nrequired_permissions: []\n---\n",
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
        assert_eq!(
            doc.metadata.id,
            Uuid::parse_str("123e4567-e89b-12d3-a456-426614174000").unwrap()
        );

        // Save document
        doc.save().await.unwrap();

        // File(s) must be unchanged
        let content = fs::read_to_string(&dir.join("doc.csv")).await.unwrap();
        assert_eq!(content, "a,b,c\n1,2,3");
        let metadata = fs::read_to_string(&dir.join(format!("doc.csv.{}", METADATA_EXTENSION)))
            .await
            .unwrap();
        assert_eq!(
            metadata,
            "---\nid: 123e4567-e89b-12d3-a456-426614174000\nmime: text/csv\nmetadata_location: metadata-file\nrequired_permissions: []\n---\n"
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
        doc.save().await.unwrap();

        // File(s) must be unchanged
        let content = fs::read_to_string(&dir.join("doc.pdf")).await.unwrap();
        assert_eq!(
            content,
            "%PDF-1.4\n%âãÏÓ\n1 0 obj\n<< /Type /Catalog >>\nendobj\ntrailer\n<< /Root 1 0 R >>\n%%EOF"
        );
        let metadata_path = dir.join(format!("doc.pdf.{}", METADATA_EXTENSION));
        assert_eq!(fs::try_exists(metadata_path).await.unwrap(), false);
    }

    #[tokio::test]
    #[test_log::test]
    async fn pdf_with_metadata_without_text() {
        let dir = TempTree::new(fs_tree! {
            "doc.pdf" => "%PDF-1.4\n%âãÏÓ\n1 0 obj\n<< /Type /Catalog >>\nendobj\ntrailer\n<< /Root 1 0 R >>\n%%EOF",
            format!("doc.pdf.{}", METADATA_EXTENSION) => "---\nid: 123e4567-e89b-12d3-a456-426614174000\nmime: application/pdf\nmetadata_location: metadata-file\nrequired_permissions: []\n---\n",
        }).await.unwrap();
        let collection = Collection::open(&dir).await.unwrap();

        // Load document
        let mut doc = Document::open(collection.clone(), &dir.join("doc.pdf"))
            .await
            .unwrap();
        assert_eq!(doc.path(), "doc.pdf");
        assert_eq!(doc.text().await.unwrap().export(&mut None), None);
        assert_eq!(
            doc.metadata.id,
            Uuid::parse_str("123e4567-e89b-12d3-a456-426614174000").unwrap()
        );

        // Save document
        doc.save().await.unwrap();

        // File(s) must be unchanged
        let content = fs::read_to_string(&dir.join("doc.pdf")).await.unwrap();
        assert_eq!(
            content,
            "%PDF-1.4\n%âãÏÓ\n1 0 obj\n<< /Type /Catalog >>\nendobj\ntrailer\n<< /Root 1 0 R >>\n%%EOF"
        );
        let metadata = fs::read_to_string(&dir.join(format!("doc.pdf.{}", METADATA_EXTENSION)))
            .await
            .unwrap();
        assert_eq!(
            metadata,
            "---\nid: 123e4567-e89b-12d3-a456-426614174000\nmime: application/pdf\nmetadata_location: metadata-file\nrequired_permissions: []\n---\n"
        );
    }

    #[tokio::test]
    #[test_log::test]
    async fn pdf_with_text_and_metadata() {
        let dir = TempTree::new(fs_tree! {
            "doc.pdf" => "%PDF-1.4\n%âãÏÓ\n1 0 obj\n<< /Type /Catalog >>\nendobj\ntrailer\n<< /Root 1 0 R >>\n%%EOF",
            format!("doc.pdf.{}", METADATA_EXTENSION) => "---\nid: 123e4567-e89b-12d3-a456-426614174000\nmime: application/pdf\nmetadata_location: metadata-file\nrequired_permissions: []\n---\nHello world",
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
        assert_eq!(
            doc.metadata.id,
            Uuid::parse_str("123e4567-e89b-12d3-a456-426614174000").unwrap()
        );

        // Save document
        doc.save().await.unwrap();

        // File(s) must be unchanged
        let content = fs::read_to_string(&dir.join("doc.pdf")).await.unwrap();
        assert_eq!(
            content,
            "%PDF-1.4\n%âãÏÓ\n1 0 obj\n<< /Type /Catalog >>\nendobj\ntrailer\n<< /Root 1 0 R >>\n%%EOF"
        );
        let metadata = fs::read_to_string(&dir.join(format!("doc.pdf.{}", METADATA_EXTENSION)))
            .await
            .unwrap();
        assert_eq!(
            metadata,
            "---\nid: 123e4567-e89b-12d3-a456-426614174000\nmime: application/pdf\nmetadata_location: metadata-file\nrequired_permissions: []\n---\nHello world"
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
            &[],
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
            &[],
        )
        .await
        .unwrap();
        doc.text
            .get_mut()
            .unwrap()
            .import(Some("Hello world"), None);
        doc.save().await.unwrap();

        let content = fs::read_to_string(&dir.join("doc.md")).await.unwrap();
        let expected_metadata = serde_yaml_ng::to_string(&doc.metadata).unwrap();
        assert_eq!(
            content,
            format!("---\n{}---\nHello world", expected_metadata)
        );
        assert!(
            !fs::try_exists(dir.join(format!("doc.md.{}", METADATA_EXTENSION)))
                .await
                .unwrap()
        );

        let reopened = Document::open(collection, &dir.join("doc.md"))
            .await
            .unwrap();
        assert_eq!(reopened.id(), doc.id());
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

        let err = Document::create(collection, &dir.join("doc.md"), NewSource::Empty, &[])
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
            &[],
        )
        .await
        .unwrap();

        assert_eq!(doc.metadata().mime, mime::IMAGE_PNG);
        assert_eq!(fs::read(&dir.join("scan.png")).await.unwrap(), b"png-bytes");
        assert!(
            fs::try_exists(dir.join(format!("scan.png.{}", METADATA_EXTENSION)))
                .await
                .unwrap()
        );

        let reopened = Document::open(collection, &dir.join("scan.png"))
            .await
            .unwrap();
        assert_eq!(reopened.id(), doc.id());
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
            &[],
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
            &[],
        )
        .await
        .unwrap_err();
        assert!(matches!(err, AccessLibraryError::FileNotFound(_)), "{err}");
        assert!(!fs::try_exists(dir.join("scan.png")).await.unwrap());
        assert!(
            !fs::try_exists(dir.join(format!("scan.png.{}", METADATA_EXTENSION)))
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    #[test_log::test]
    async fn create_keeps_existing_sidecar_when_source_is_missing() {
        let sidecar = format!("scan.png.{}", METADATA_EXTENSION);
        let dir = TempTree::new(fs_tree! {
            sidecar.clone() => "orphaned metadata",
        })
        .await
        .unwrap();
        let collection = Collection::open(&dir).await.unwrap();

        let err = Document::create(
            collection,
            &dir.join("scan.png"),
            NewSource::Bytes(&b"png-bytes".to_vec()),
            &[],
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, AccessLibraryError::FileAlreadyExists(_)),
            "{err}"
        );
        assert_eq!(
            fs::read_to_string(&dir.join(&sidecar)).await.unwrap(),
            "orphaned metadata"
        );
        assert!(!fs::try_exists(dir.join("scan.png")).await.unwrap());
    }

    #[tokio::test]
    #[test_log::test]
    async fn unknown_permission_name_is_an_error() {
        let dir = TempTree::new(fs_tree! {
            "doc.md" => "---\nid: 123e4567-e89b-12d3-a456-426614174000\nmime: text/markdown\nrequired_permissions: [no-such-permission]\n---\nhello",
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
            "doc.md" => "---\nid: 123e4567-e89b-12d3-a456-426614174000\nmime: text/markdown\n---\nhello world",
        })
        .await
        .unwrap();
        let collection = Collection::open(&dir).await.unwrap();

        let mut doc = Document::open(collection.clone(), &dir.join("doc.md"))
            .await
            .unwrap();
        assert_eq!(doc.permissions_required(), &[ON_DEVICE]);

        // The next save records the default explicitly, so a reopened document stays restricted.
        doc.save().await.unwrap();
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
        assert_eq!(doc.metadata.metadata_location, MetadataLocation::None);

        // Metadata may only be changed once the text is loaded
        doc.text().await.unwrap();
        doc.metadata.required_permissions = Vec::new();
        doc.text.get_mut().unwrap().import(Some("changed"), None);
        let err = doc.save().await.unwrap_err();
        assert!(
            matches!(
                err,
                AccessLibraryError::MetadataLocation(MetadataLocation::None, _)
            ),
            "{err}"
        );

        assert_eq!(
            fs::read_to_string(&dir.join("notes.txt")).await.unwrap(),
            "hello"
        );
        assert!(
            !fs::try_exists(dir.join(format!("notes.txt.{}", METADATA_EXTENSION)))
                .await
                .unwrap()
        );
    }

    // Lazy loading

    const PDF: &[u8] = b"%PDF";
    const INVALID_UTF8: &[u8] = b"\xff\xfe";

    /// Contents of a Markdown file with its metadata in front matter.
    fn markdown_file(permission: &str, text: &str) -> String {
        format!(
            "---\nid: 123e4567-e89b-12d3-a456-426614174000\nmime: text/markdown\nrequired_permissions: [{permission}]\n---\n{text}"
        )
    }

    /// Contents of a sidecar file. `text` is only meaningful for binary sources.
    fn sidecar_file(mime: &str, permission: &str, text: &str) -> String {
        format!(
            "---\nid: 123e4567-e89b-12d3-a456-426614174000\nmime: {mime}\nmetadata_location: metadata-file\nrequired_permissions: [{permission}]\n---\n{text}"
        )
    }

    async fn open_doc(dir: &TempTree<'_>, name: &str) -> Document {
        let collection = Collection::open(dir).await.unwrap();
        Document::open(collection, &dir.join(name)).await.unwrap()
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
            "doc.pdf.mark" => {
                [sidecar_file("application/pdf", "public", "").as_bytes(), INVALID_UTF8].concat()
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
            "doc.pdf.mark" => { sidecar_file("application/pdf", "public", "old") },
        })
        .await
        .unwrap();
        let doc = open_doc(&dir, "doc.pdf").await;

        dir.add(fs_tree! {
            "doc.pdf.mark" => { sidecar_file("application/pdf", "on-device", "secret") },
        })
        .await
        .unwrap();
        assert_changed_on_disk(&doc).await;
    }

    #[tokio::test]
    async fn text_is_refused_after_sidecar_of_text_source_changes() {
        let mut dir = TempTree::new(fs_tree! {
            "doc.txt" => "old",
            "doc.txt.mark" => { sidecar_file("text/plain", "public", "") },
        })
        .await
        .unwrap();
        let doc = open_doc(&dir, "doc.txt").await;

        dir.add(fs_tree! {
            "doc.txt" => "secret",
            "doc.txt.mark" => { sidecar_file("text/plain", "on-device", "") },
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
            "doc.txt.mark" => { sidecar_file("text/plain", "on-device", "") },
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

        let result = doc.save().await;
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

        assert!(doc.save().await.is_err());
        assert_eq!(fs::read(dir.join("doc.md")).await.unwrap(), unreadable);
    }

    #[tokio::test]
    async fn save_keeps_unread_text_in_source_file() {
        let dir = TempTree::new(fs_tree! {
            "doc.md" => { markdown_file("public", "hello world") },
        })
        .await
        .unwrap();

        open_doc(&dir, "doc.md").await.save().await.unwrap();

        let reopened = open_doc(&dir, "doc.md").await;
        assert_eq!(read_text(&reopened).await.as_deref(), Some("hello world"));
    }

    #[tokio::test]
    async fn save_keeps_unread_text_parts_in_sidecar() {
        let dir = TempTree::new(fs_tree! {
            "doc.pdf" => PDF,
            "doc.pdf.mark" => "---
id: 123e4567-e89b-12d3-a456-426614174000
mime: application/pdf
metadata_location: metadata-file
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

        open_doc(&dir, "doc.pdf").await.save().await.unwrap();

        let reopened = open_doc(&dir, "doc.pdf").await;
        let text = reopened.text().await.unwrap();
        let parts: Vec<_> = text.parts().map(|p| (p.id(), p.content())).collect();
        assert_eq!(parts, [("1", "one"), ("2", "two")]);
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
}
