use std::{
    collections::{HashMap, hash_map::Entry},
    io,
    path::{Path, PathBuf},
};

use tokio::fs;
use tracing::warn;

use crate::{
    chunking::Chunker,
    extension,
    library::{CACHE_DIR, COLLECTION_CONFIG_DIR, Collection},
};
pub(crate) use chunks::{ChunkCache, ChunkData};

mod chunks;

fn chunk_cache_path(cache_dir: &Path, chunker_alias: &str) -> PathBuf {
    cache_dir.join(format!("{}.json", chunker_alias))
}

/// Moves a cache directory, if it exists. Replaces any cache left behind at the destination.
async fn move_dir(from: &Path, to: &Path) -> io::Result<()> {
    if fs::try_exists(to).await? && !super::is_case_change(from, to).await {
        fs::remove_dir_all(to).await?;
    }
    if fs::try_exists(from).await? {
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent).await?;
        }
        fs::rename(from, to).await?;
    }
    Ok(())
}

/// Copies the files directly in `from`, replacing anything left at `to` by an earlier document.
async fn copy_files(from: &Path, to: &Path) -> io::Result<()> {
    if fs::try_exists(to).await? {
        fs::remove_dir_all(to).await?;
    }
    if !fs::try_exists(from).await? {
        return Ok(());
    }
    fs::create_dir_all(to).await?;
    let mut entries = fs::read_dir(from).await?;
    while let Some(entry) = entries.next_entry().await? {
        if entry.file_type().await?.is_file() {
            fs::copy(entry.path(), to.join(entry.file_name())).await?;
        }
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub(super) struct Cache {
    /// `None` if the cache is only kept in memory.
    cache_dir: Option<PathBuf>,
    /// Caches with the files they are stored in, if any.
    chunks: HashMap<extension::Id<dyn Chunker>, (Option<PathBuf>, ChunkCache)>,
}

impl Cache {
    /// Creates the cache of the document at `doc_path`, which must be inside the collection.
    ///
    /// It is stored in the collection's config directory, under the path of the document. If there
    /// is no config directory, nothing is stored, so that using a plain folder does not add files
    /// to it.
    pub async fn new(doc_path: &Path, collection: &Collection) -> Self {
        let cache_dir = if collection.is_persistent().await {
            let rel_path = doc_path
                .strip_prefix(collection.path())
                .expect("document should be inside its collection");
            // .../collection/.markhor/cache/folder/doc.md
            let config_dir = collection.path().join(COLLECTION_CONFIG_DIR);
            Some(config_dir.join(CACHE_DIR).join(rel_path))
        } else {
            None
        };
        Cache::with_cache_dir(cache_dir)
    }

    /// Moves the cache along with its document, which is now at `doc_path`. If this fails, the cache
    /// will have to be rebuilt.
    pub async fn move_to(&mut self, doc_path: &Path, collection: &Collection) {
        let old_dir = self.cache_dir.take();
        self.cache_dir = Cache::new(doc_path, collection).await.cache_dir;

        if let (Some(old), Some(new)) = (&old_dir, &self.cache_dir)
            && let Err(e) = move_dir(old, new).await
        {
            warn!("Could not move cache from {old:?} to {new:?}: {e}");
        }
        for (path, _) in self.chunks.values_mut() {
            let file_name = path.as_deref().and_then(Path::file_name);
            *path = match (&self.cache_dir, file_name) {
                (Some(dir), Some(file_name)) => Some(dir.join(file_name)),
                _ => None,
            };
        }
    }

    /// Copies the stored cache of the document at `from` for its copy at `to`. If this fails, the cache
    /// of the copy will have to be rebuilt.
    pub async fn copy(from: &Path, to: &Path, collection: &Collection) {
        let from = Cache::new(from, collection).await.cache_dir;
        let to = Cache::new(to, collection).await.cache_dir;
        if let (Some(from), Some(to)) = (from, to)
            && let Err(e) = copy_files(&from, &to).await
        {
            warn!("Could not copy cache from {from:?} to {to:?}: {e}");
        }
    }

    fn with_cache_dir(cache_dir: Option<PathBuf>) -> Self {
        Self {
            cache_dir,
            chunks: HashMap::new(),
        }
    }

    /// Returns the chunk cache for `chunker_id`, loading it from its file or
    /// creating an empty one if no file exists yet. Uses the lossy alias for
    /// the file name unless that name is taken by another chunker, either
    /// loaded in this session or recorded in an existing file.
    pub async fn chunks(
        &mut self,
        chunker_id: extension::Id<dyn Chunker>,
    ) -> io::Result<&mut ChunkCache> {
        let Some(cache_dir) = &self.cache_dir else {
            let entry = self.chunks.entry(chunker_id);
            let (_, cache) = entry.or_insert_with_key(|id| (None, ChunkCache::new(id)));
            return Ok(cache);
        };
        let lossy_path = chunk_cache_path(cache_dir, &chunker_id.lossy_alias());
        let lossy_taken = self
            .chunks
            .values()
            .any(|(path, _)| path.as_ref() == Some(&lossy_path));

        match self.chunks.entry(chunker_id) {
            Entry::Occupied(entry) => Ok(&mut entry.into_mut().1),
            Entry::Vacant(entry) => {
                let chunker_id = entry.key();
                let hashed_path = chunk_cache_path(cache_dir, &chunker_id.hashed_alias());
                let candidates = if lossy_taken {
                    vec![hashed_path]
                } else {
                    vec![lossy_path, hashed_path]
                };
                for path in candidates {
                    match fs::read(&path).await {
                        Ok(bytes) => {
                            let cache: ChunkCache = serde_json::from_slice(&bytes)
                                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                            if cache.is_for(chunker_id) {
                                return Ok(&mut entry.insert((Some(path), cache)).1);
                            }
                            // File belongs to another chunker; try the next candidate.
                        }
                        Err(e) if e.kind() == io::ErrorKind::NotFound => {
                            let cache = ChunkCache::new(chunker_id);
                            return Ok(&mut entry.insert((Some(path), cache)).1);
                        }
                        Err(e) => return Err(e),
                    }
                }
                Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "no usable chunk cache file for chunker '{}'",
                        entry.key().hashed_alias()
                    ),
                ))
            }
        }
    }

    /// Returns the chunk cache for `chunker_id` if it is already loaded. Does not touch the disk.
    pub(crate) fn loaded_chunks(
        &self,
        chunker_id: &extension::Id<dyn Chunker>,
    ) -> Option<&ChunkCache> {
        self.chunks.get(chunker_id).map(|(_, cache)| cache)
    }

    pub async fn save(&self) -> io::Result<()> {
        let Some(cache_dir) = &self.cache_dir else {
            return Ok(());
        };
        if self.chunks.is_empty() {
            return Ok(());
        }
        fs::create_dir_all(cache_dir).await?;
        for (path, chunk_cache) in self.chunks.values() {
            let Some(path) = path else { continue };
            let bytes = serde_json::to_vec(chunk_cache).map_err(io::Error::other)?;
            fs::write(path, bytes).await?;
        }
        Ok(())
    }

    pub async fn save_and_free(mut self) -> Result<(), std::io::Error> {
        self.save().await?;
        self.chunks.clear();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        chunking::test_chunker::{FixedSizeChunker, FixedSizeChunkerExtension},
        extension::{Comp, Extension, TryIntoComp},
        library::document::text::{PartBuf, TextData},
    };
    use std::collections::HashSet;
    use tempfile::tempdir;

    /// Same name and configuration as `FixedSizeChunkerExtension`, but a different URI, so its
    /// lossy alias collides with that chunker's while its hashed alias does not.
    struct OtherUriChunkerExtension;

    impl Extension for OtherUriChunkerExtension {
        fn uri(&self) -> &str {
            "markhor://test-other-fixed-size"
        }

        fn name(&self) -> &str {
            "Fixed Size Chunker"
        }

        fn description(&self) -> &str {
            "Fixed size chunker registered under a different URI"
        }

        fn chunkers(&self) -> Vec<Box<dyn Chunker>> {
            vec![Box::new(FixedSizeChunker::new(5))]
        }
    }

    fn chunker_id(extension: impl Extension + 'static) -> extension::Id<dyn Chunker> {
        let comp: Comp<dyn Chunker> = TryIntoComp(extension).try_into().unwrap();
        extension::Id::from(&comp)
    }

    fn fixed_size_comp() -> Comp<dyn Chunker> {
        TryIntoComp(FixedSizeChunkerExtension::new(5))
            .try_into()
            .unwrap()
    }

    fn json_path(dir: &Path, alias: &str) -> PathBuf {
        dir.join(format!("{alias}.json"))
    }

    fn read_chunk_cache(path: &Path) -> ChunkCache {
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    #[tokio::test]
    async fn save_writes_chunk_cache_under_lossy_alias() {
        let dir = tempdir().unwrap();
        let id = chunker_id(FixedSizeChunkerExtension::new(5));
        let mut cache = Cache::with_cache_dir(Some(dir.path().to_path_buf()));

        cache.chunks(id.clone()).await.unwrap();
        cache.save().await.unwrap();

        let saved = read_chunk_cache(&json_path(dir.path(), &id.lossy_alias()));
        assert!(saved.is_for(&id));
    }

    #[tokio::test]
    async fn reload_restores_validated_chunks() {
        let dir = tempdir().unwrap();
        let id = chunker_id(FixedSizeChunkerExtension::new(5));
        let text_data: TextData = [PartBuf::new("a", "hello world")].into_iter().collect();
        let chunker = fixed_size_comp();

        let mut cache = Cache::with_cache_dir(Some(dir.path().to_path_buf()));
        cache
            .chunks(id.clone())
            .await
            .unwrap()
            .make_valid(&text_data.view(), &chunker)
            .unwrap();
        cache.save().await.unwrap();

        let mut reloaded = Cache::with_cache_dir(Some(dir.path().to_path_buf()));
        let loaded = reloaded.chunks(id).await.unwrap();
        assert!(loaded.is_valid(&text_data.view()));
        assert_eq!(loaded.part("a").len(), 3);
    }

    #[tokio::test]
    async fn foreign_file_at_lossy_name_is_left_alone_and_hashed_name_used() {
        let dir = tempdir().unwrap();
        let id = chunker_id(FixedSizeChunkerExtension::new(5));
        let other = chunker_id(OtherUriChunkerExtension);
        let foreign = ChunkCache::new(&other);
        std::fs::write(
            json_path(dir.path(), &id.lossy_alias()),
            serde_json::to_vec(&foreign).unwrap(),
        )
        .unwrap();

        let mut cache = Cache::with_cache_dir(Some(dir.path().to_path_buf()));
        cache.chunks(id.clone()).await.unwrap();
        cache.save().await.unwrap();

        let still_foreign = read_chunk_cache(&json_path(dir.path(), &id.lossy_alias()));
        assert!(still_foreign.is_for(&other));
        let ours = read_chunk_cache(&json_path(dir.path(), &id.hashed_alias()));
        assert!(ours.is_for(&id));
    }

    #[tokio::test]
    async fn same_lossy_alias_in_one_session_gets_distinct_files() {
        let dir = tempdir().unwrap();
        let a = chunker_id(FixedSizeChunkerExtension::new(5));
        let b = chunker_id(OtherUriChunkerExtension);
        assert_eq!(a.lossy_alias(), b.lossy_alias());
        assert_ne!(a.hashed_alias(), b.hashed_alias());

        let mut cache = Cache::with_cache_dir(Some(dir.path().to_path_buf()));
        cache.chunks(a.clone()).await.unwrap();
        cache.chunks(b.clone()).await.unwrap();
        cache.save().await.unwrap();

        let files: HashSet<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(files.len(), 2);
    }
}
