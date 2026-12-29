use std::{
    collections::{HashMap, HashSet},
    mem,
    path::PathBuf,
    sync::Arc,
};

use thiserror::Error;
use tracing::{debug, error, instrument, trace};

use crate::{
    chunking::Chunker,
    embedding::{Embedding, EmbeddingError, EmbeddingModel},
    extension::{Comp, Id},
    library::{
        AccessLibraryError, ChunkDocumentError, ChunkIdx, Collection, Document, HashValue,
        OnTextConflict, Scope,
    },
    vector_store::{DocVersionId, VectorView},
};

pub struct Retriever {
    collection: Collection,
    scope: Scope,
    docs: HashMap<PathBuf, IncludedDoc>,
    chunker: Comp<dyn Chunker>,
    embedder: Comp<dyn EmbeddingModel>,
    embeddings: VectorView,
}

impl Retriever {
    #[instrument(skip(chunker, embedder))]
    pub async fn new(
        collection: Collection,
        scope: Scope,
        chunker: Comp<dyn Chunker>,
        embedder: Comp<dyn EmbeddingModel>,
    ) -> Result<Self, InitRetrieverError> {
        debug!("Initializing retriever for scope {:?}", scope);
        let vector_store = collection.vector_store(&embedder);
        let utils = Arc::new((chunker, embedder));

        // Collect complete list of documents and identify which are not yet included in the
        // vector store.
        let mut loaded_docs = Vec::new();
        let mut doc_map = HashMap::new();
        let mut doc_stream = scope.docs(&collection).await?;
        while let Some(doc) = doc_stream.next_doc().await? {
            let hash = match doc.doc_hash().await {
                Ok(hash) => hash,
                // Hashing loads the text. As when listing a folder, one unreadable file must not
                // stop the others from being included.
                Err(e) => {
                    error!("Skipping {}: {e}", doc.path().display());
                    continue;
                }
            };
            trace!("Found doc {} with hash {:?}", doc.path().display(), hash);
            doc_map.insert(doc.path().to_path_buf(), IncludedDoc::OnDisk(hash));
            loaded_docs.push((doc, hash));
        }

        let doc_versions: Vec<_> = loaded_docs
            .iter()
            .map(|(doc, hash)| (doc.path().to_path_buf(), *hash))
            .collect();

        let view = match vector_store.select(doc_versions.iter().cloned()).await {
            Ok(view) => {
                debug!("All documents found in vector store");
                view
            }
            Err(missing_vec) => {
                // Retrieve/generate vectors concurrently
                let missing_set = missing_vec.into_iter().collect::<HashSet<_>>();
                let (tx, rx) = tokio::sync::mpsc::channel(100);
                let mut tasks = Vec::new();
                for (doc, hash) in loaded_docs {
                    if missing_set.contains(&(doc.path().to_path_buf(), hash)) {
                        debug!(
                            "Doc {} is missing from vector store, generating vectors",
                            doc.path().display()
                        );
                        let task =
                            tokio::spawn(Self::send_doc_vectors(doc, utils.clone(), tx.clone()));
                        tasks.push(task);
                    }
                }

                mem::drop(tx); // Close the channel so the vector store knows when to stop waiting for more docs

                // Insert vectors into vector store
                vector_store.insert_docs(rx).await;

                // Check for embedding errors
                for task in tasks {
                    task.await.unwrap()?;
                }
                debug!("All missing document vectors generated and inserted into vector store");

                // TODO: consider adjusting type or signature to reduce monomorphization
                vector_store.select(doc_versions).await.unwrap()
            }
        };

        let (chunker, embedder) = Arc::into_inner(utils).unwrap();

        Ok(Self {
            collection,
            scope,
            docs: doc_map,
            chunker,
            embedder,
            embeddings: view,
        })
    }

    #[instrument(skip_all, fields(doc_path = %doc.path().display()), level = "debug", err)]
    async fn send_doc_vectors(
        mut doc: Document,
        utils: Arc<(Comp<dyn Chunker>, Comp<dyn EmbeddingModel>)>,
        sender: tokio::sync::mpsc::Sender<(DocVersionId, Vec<(ChunkIdx, HashValue, Embedding)>)>,
    ) -> Result<(), InitRetrieverError> {
        let doc_path = doc.path().display().to_string();
        debug!("Processing doc {} for embedding generation", doc_path);
        let chunker = &utils.0;
        let embedder = &utils.1;

        let id = DocVersionId::from_document(&doc).await?;
        let embedder_id = Id::<dyn EmbeddingModel>::from(embedder);
        let chunker_id = Id::<dyn Chunker>::from(chunker);
        let vectors = {
            let mut text = doc.chunked_text(chunker).await?;
            let mut vectors = Vec::new();
            for mut part in text.parts_mut() {
                let content = part.content();
                let part_id = part.id();
                for (chunk_idx, chunk) in part.chunks_mut().iter_mut().enumerate() {
                    let idx = ChunkIdx::new(chunker_id.clone(), part_id, chunk_idx);
                    if let Some(emb) = chunk.embedding(&embedder_id) {
                        trace!(
                            "Found embedding for chunk {:?} in doc {}, reusing",
                            idx, doc_path
                        );
                        vectors.push((idx, *chunk.hash(), emb.clone()));
                        continue;
                    }
                    trace!(
                        "Generating embedding for chunk {:?} in doc {}",
                        idx, doc_path
                    );
                    let chunk_text = &content[chunk.range().clone()];
                    let mut embs = embedder.embed(&[chunk_text]).await?;
                    let emb = embs.pop().unwrap();
                    chunk.set_embedding(&embedder_id, emb.clone());
                    vectors.push((idx, chunk.hash().clone(), emb));
                }
            }
            vectors
        };
        sender.send((id, vectors)).await.unwrap();
        // Save document with new embeddings so they can be loaded from disk later
        doc.save(OnTextConflict::Fail).await?;
        Ok(())
    }

    pub async fn top_k(
        &self,
        query: Embedding,
        k: usize,
    ) -> Result<Vec<(Arc<Document>, ChunkIdx, f32)>, RetrieveTopKError> {
        let results = self.embeddings.top_k(query, k).await;
        // TODO: load docs concurrently
        let mut output = Vec::new();
        for r in results {
            let doc = match self.docs.get(&r.doc_path).unwrap() {
                IncludedDoc::InMemory(doc) => {
                    assert_eq!(doc.doc_hash().await?, r.doc_hash);
                    doc.clone()
                }
                IncludedDoc::OnDisk(hash) => {
                    let path = &r.doc_path;
                    assert_eq!(hash, &r.doc_hash);
                    trace!("Loading doc {} from disk for top-k result", path.display());
                    let mut doc = self.collection.document(path).await?;
                    // Load the chunks so the result can be read through `Document::loaded_text`
                    doc.chunked_text(&self.chunker).await?;
                    Arc::new(doc)
                }
            };
            output.push((doc, r.chunk_idx, r.similarity));
        }
        Ok(output)
    }
}

/// Errors that can occur when retrieving the top-k chunks for a query.
#[derive(Debug, thiserror::Error)]
pub enum RetrieveTopKError {
    /// An error occurred while loading a document from the collection.
    #[error("Retrieving top-k chunks failed due to error accessing library: {0}")]
    Library(#[from] AccessLibraryError),

    /// An error occurred while chunking a loaded document.
    #[error("Retrieving top-k chunks failed due to chunking error: {0}")]
    Chunk(#[from] ChunkDocumentError),
}

enum IncludedDoc {
    InMemory(Arc<Document>),
    OnDisk(HashValue),
}

#[derive(Debug, Error)]
pub enum InitRetrieverError {
    /// An error occurred while accessing the document or collection storage.
    #[error("Retriever initialization failed due to error accessing library: {0}")]
    Library(#[from] AccessLibraryError),

    /// An error occurred while chunking a document to prepare it for embedding.
    #[error("Retriever initialization failed due to chunking error: {0}")]
    Chunk(#[from] ChunkDocumentError),

    /// An error occurred while generating or retrieving an embedding for a document chunk.
    #[error("Retriever initialization failed due to embedding error: {0}")]
    Embedding(#[from] EmbeddingError),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunking::test_chunker::FixedSizeChunkerExtension;
    use crate::embedding::test_utils::MockEmbedderExtension;
    use crate::extension::TryIntoComp;
    use crate::library::fs_test_utils::{TempTree, fs_tree};

    #[tokio::test]
    async fn retriever_initialization() {
        let dir = TempTree::new(fs_tree! {
            //             /-- chunk 0 ---------------\/-- chunk 1 ---------------\/-- chunk 2 --\
            "doc1.txt" => "The cat sat on the big mat. The dog sat on the big mat.",
            "doc2.txt" => "The one bug is big and fat. The other bug is small and skinny.",
        })
        .await
        .unwrap();

        let collection = Collection::open(&dir).await.unwrap();
        let scope = Scope::from(collection.root());

        let chunker = TryIntoComp(FixedSizeChunkerExtension::new(28))
            .try_into()
            .unwrap();
        let embedder: Comp<dyn EmbeddingModel> = TryIntoComp(MockEmbedderExtension::new(
            // Our 3-letter "anchor" words for predictable similarity
            vec![
                "the", "and", "cat", "dog", "bug", "big", "mat", "sat", "fat", "bad",
            ],
        ))
        .try_into()
        .unwrap();
        let sample = embedder
            .embed(&["The cat sat on the big mat."])
            .await
            .unwrap()
            .pop()
            .unwrap();
        let retriever = Retriever::new(collection, scope, chunker, embedder)
            .await
            .unwrap();

        // Verify that the retriever has initialized with the expected number of documents and chunks
        let view = retriever.embeddings;
        assert_eq!(view.doc_count().await, 2);
        assert_eq!(view.chunk_count().await, 5);

        // Top-k search
        let results = view.top_k(sample.clone(), 4).await;
        assert_eq!(results.len(), 4);
        assert!((results[0].similarity - 1.0).abs() < 1e-6); // Exact match
        assert!((results[1].similarity - 1.0).abs() > 0.1); // Similar but not exact
        assert!((results[1].similarity - 1.0).abs() < 0.2);
        assert!((results[2].similarity - 1.0).abs() < 0.6); // Not very similar
        assert!((results[3].similarity - 1.0).abs() < 0.6);
    }

    #[tokio::test]
    async fn unreadable_document_does_not_stop_indexing() {
        let dir = TempTree::new(fs_tree! {
            "good.txt" => "The cat sat.",
            "broken.txt" => b"\xff\xfe",
        })
        .await
        .unwrap();
        let collection = Collection::open(&dir).await.unwrap();
        let scope = Scope::from(collection.root());
        let chunker = TryIntoComp(FixedSizeChunkerExtension::new(28))
            .try_into()
            .unwrap();
        let embedder: Comp<dyn EmbeddingModel> =
            TryIntoComp(MockEmbedderExtension::new(vec!["the", "cat"]))
                .try_into()
                .unwrap();
        let query = embedder.embed(&["The cat sat."]).await.unwrap().remove(0);

        let retriever = Retriever::new(collection, scope, chunker, embedder)
            .await
            .unwrap();

        let results = retriever.top_k(query, 10).await.unwrap();
        let paths: Vec<_> = results.iter().map(|(doc, ..)| doc.path()).collect();
        assert_eq!(paths, [std::path::Path::new("good.txt")]);
    }

    #[tokio::test]
    async fn copied_document_is_found_separately() {
        const NOTE: &str =
            "---\nid: 123e4567-e89b-12d3-a456-426614174000\nmime: text/markdown\n---\nThe cat sat.";
        let dir = TempTree::new(fs_tree! {
            "copy.md" => NOTE,
            "note.md" => NOTE,
        })
        .await
        .unwrap();
        let collection = Collection::open(&dir).await.unwrap();
        let scope = Scope::from(collection.root());
        let chunker = TryIntoComp(FixedSizeChunkerExtension::new(28))
            .try_into()
            .unwrap();
        let embedder: Comp<dyn EmbeddingModel> =
            TryIntoComp(MockEmbedderExtension::new(vec!["the", "cat"]))
                .try_into()
                .unwrap();
        let query = embedder.embed(&["The cat sat."]).await.unwrap().remove(0);

        let retriever = Retriever::new(collection, scope, chunker, embedder)
            .await
            .unwrap();

        let results = retriever.top_k(query, 10).await.unwrap();
        let mut names: Vec<_> = results.iter().map(|(doc, ..)| doc.name()).collect();
        names.sort();
        assert_eq!(names, ["copy", "note"]);
    }

    #[tokio::test]
    async fn send_doc_vectors_reuses_stored_embeddings() {
        let dir = TempTree::new(fs_tree! {
            "doc.txt" => "The cat sat.",
        })
        .await
        .unwrap();
        let collection = Collection::open(&dir).await.unwrap();
        let chunker: Comp<dyn Chunker> = TryIntoComp(FixedSizeChunkerExtension::new(4))
            .try_into()
            .unwrap();
        let embedder: Comp<dyn EmbeddingModel> =
            TryIntoComp(MockEmbedderExtension::new(vec!["the", "cat"]))
                .try_into()
                .unwrap();
        let embedder_id = Id::<dyn EmbeddingModel>::from(&embedder);
        let stored = Embedding::from(vec![42.0]);

        let mut doc = collection.document(&dir.join("doc.txt")).await.unwrap();
        {
            let mut text = doc.chunked_text(&chunker).await.unwrap();
            let mut part = text.parts_mut().next().unwrap();
            part.chunks_mut()[0].set_embedding(&embedder_id, stored.clone());
        }

        let utils = Arc::new((chunker, embedder));
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        Retriever::send_doc_vectors(doc, utils, tx).await.unwrap();

        let (_, vectors) = rx.recv().await.unwrap();
        assert_eq!(vectors.len(), 3);
        assert_eq!(vectors[0].2.as_ref(), stored.as_ref());
        assert_ne!(vectors[1].2.as_ref(), stored.as_ref());
    }

    #[tokio::test]
    #[test_log::test]
    async fn retriever_top_k() {
        let dir = TempTree::new(fs_tree! {
            //             /-- chunk 0 ---------------\/-- chunk 1 ---------------\/-- chunk 2 --\
            "doc1.txt" => "The cat sat on the big mat. The dog sat on the big mat.",
            "doc2.txt" => "The one bug is big and fat. The other bug is small and skinny.",
        })
        .await
        .unwrap();

        let collection = Collection::open(&dir).await.unwrap();
        let scope = Scope::from(collection.root());

        let chunker = TryIntoComp(FixedSizeChunkerExtension::new(28))
            .try_into()
            .unwrap();
        let embedder: Comp<dyn EmbeddingModel> = TryIntoComp(MockEmbedderExtension::new(
            // Our 3-letter "anchor" words for predictable similarity
            vec![
                "the", "and", "cat", "dog", "bug", "big", "mat", "sat", "fat", "bad",
            ],
        ))
        .try_into()
        .unwrap();
        let sample = embedder
            .embed(&["The cat sat on the big mat."])
            .await
            .unwrap()
            .pop()
            .unwrap();
        let retriever = Retriever::new(collection.clone(), scope, chunker, embedder)
            .await
            .unwrap();

        let results = retriever.top_k(sample.clone(), 4).await.unwrap();
        assert_eq!(results.len(), 4);
        let chunks = results
            .iter()
            .map(|(doc, idx, _sim)| {
                let text = doc.loaded_text(&idx.chunker_id).unwrap();
                let part = text.part(idx.text_part_id.as_deref()).unwrap();
                part.chunk(idx.chunk_idx).unwrap().content().to_string()
            })
            .collect::<Vec<_>>();
        assert_eq!(chunks[0], "The cat sat on the big mat. ");
        assert_eq!(chunks[1], "The dog sat on the big mat.");
        assert_eq!(chunks[2], "The one bug is big and fat. ");
        assert_eq!(chunks[3], "The other bug is small and s");
        dir.iter();
    }
}
