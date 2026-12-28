# Document chunk cache and text views (`document-chunking`)

Changes since `1689b8d`, as of `8098a00`.

## Chunking API

- **`Chunker::config_key()`** (required method). It uniquely identifies a chunker's configuration. Breaking for out-of-tree `Chunker` implementations.
- **`Chunker::chunk()`** returns `Vec<Range<usize>>` (byte ranges into the source text) instead of `Vec<ChunkData>`. The `chunking` module's `ChunkData` and `Chunk` types are removed. The `ChunkData` described below is the cache's type and is separate.
- **Per-chunker cache** (`library::document::cache`):
  - `Cache` holds one `ChunkCache` per chunker for a document, stored in `attachments/<document file name>/`.
  - Files are `.<alias>.json`. The lossy alias is used unless another chunker already claims it, in which case the hashed alias is used.
  - `Cache::chunks()` loads or creates a chunker's cache. `loaded_chunks()` is read-only and `pub(crate)`. `save()` and `save_and_free()` write JSON.
  - A file whose recorded chunker does not match is left alone.
- **`ChunkCache`** is a flat `Vec<ChunkData>` plus a per-part range index. `make_valid(text, chunker)` re-chunks only changed parts and keeps embeddings for unchanged chunks. Chunks of removed parts are dropped.
- **`ChunkData`** (public, private fields) holds a byte range, a hash, and embeddings keyed by `Id<dyn EmbeddingModel>::hashed_alias()`. `range()` and `hash()` are `pub(crate)` accessors. `embedding`/`set_embedding` are `pub(crate)`.
- **`Document::chunked_text(&mut self, chunker)`** validates or re-chunks the cache and returns `Text<'_, &mut ChunkCache>`. Errors: `ChunkDocumentError { Io, Chunker }`.
- **`Document::loaded_text(&self, chunker_id)`** is read-only and `pub(crate)`. It returns `Text<'_, &ChunkCache>` or `GetChunkedTextError { CacheNotLoaded, CacheOutdated }`. Each read checks the text hash.
- **`ChunkIdx`** is `(chunker_id: Id<dyn Chunker>, text_part_id, chunk_idx)`. It is the only type left in `document/chunks.rs`.
- **Removed:** `Document::chunks`, `chunks_mut`, `chunk`, `chunk_mut`, `chunker_cache`, `chunker_cache_mut`, `load_chunker_cache`, the `chunker_cache` field, and the old `Chunks`/`Chunk`/`ChunkMut`/`GetChunkError`/`ChunkCache`/`ChunkData` types. Also `PartData::validate_cached_chunks` and the `.chunks_*.yaml` writes. Old `.chunks_*.yaml` files are no longer read or written.
- **Removed:** the legacy `doc_cache` field, `Document::extension_cache()`, and the `.cache.yaml` read on load.

## Document and text model

- **`Text` and `Part` views** (`document::text`):
  - `Text<'a, C>` and `Part<'a, C>` are borrowed views. `Text::view()` is `pub(super)`.
  - `Text<'_, &ChunkCache>` and `Text<'_, &mut ChunkCache>` provide `chunks()`, `part()`, and `parts()`. The mutable form also provides `parts_mut()`.
  - `Part::chunk(idx)` returns `Option<ChunkRef>`. `ChunkRef::content()` slices the part's content by range.
  - `Text::with_chunks` validates the cache before building a view, so chunked views cannot be stale.
- **Mutable access:** `Document::text_mut()` returns `TextMut<'_>` with `push_part(id, content)` and `parts_mut()`. `PartMut` has `id()`, `content()`, and `content_mut()`. `TextMut::hash()` is also available.
- **Storage:** `TextData` and `PartData` are `pub(crate)`. They are no longer part of the public API. `Text::parts()` returns `Part` views, not a slice.
- **`Document::save()`** persists the new chunk cache and no longer writes the old `.chunks_*.yaml`.
- **Call sites:** `markhor/src/import/mod.rs` builds parts as `(id, content)` tuples and uses `push_part`.
- **`Document` field `cache` changed to new cache.** The new chunk cache is the `cache` field.

## Extension IDs

- **`extension::Id`**, generic over its kind (`Id<dyn Chunker>`, `Id<dyn ChatModel>`, `Id<dyn EmbeddingModel>`, `Id<dyn Extension>`):
  - `hashed_alias()` is filesystem-safe and collision-resistant. `lossy_alias()` is readable and may collide.
  - `kind()` returns `Option<ComponentKind>`.
  - Conversions: `From<&Comp<T>>`, upcast to `Id`, and checked downcast `TryFrom<Id> for Id<T>` (error `TryFromIdError`).
- **`ComponentType` renamed to `ComponentKind`.** `Comp::component_type()` is now `Comp::kind()`.
- **`Id<dyn EmbeddingModel>`** replaces `metadata_id()` strings for embedder caches:
  - `collection.rs` keys its `VectorStore` map by `Id<dyn EmbeddingModel>`.
  - Chunk embeddings are keyed by `hashed_alias()`, which is filesystem-safe and stable. `Id` is not serializable, so this is the key form.
- **`ChunkIdx.chunker_id`** is `Id<dyn Chunker>`, not a string.
- **`embedding::test_utils::test_embedder_id()`** is a new helper.

## Retriever and vector store

- **`send_doc_vectors`** uses `chunked_text`. It iterates `parts_mut()` and `chunks_mut()`, reuses stored embeddings, and otherwise embeds and stores them. Errors: `InitRetrieverError::Chunk(ChunkDocumentError)`.
- **`top_k`** calls `chunked_text` on the owned document before wrapping it in `Arc`, so results can be read through `loaded_text`. Errors: `RetrieveTopKError { Library, Chunk }`.
- **`vector_store` tests** build `ChunkIdx` from a real chunker ID.
- **Tests added:** `send_doc_vectors_reuses_stored_embeddings`, `loaded_text_*`, `chunked_text_*`, `save` and reload tests for the chunk cache, and `Part::chunk`/`mutating_part_content_via_text_mut_invalidates_hash`.

## Known gaps

- Lazy text loading is still `unimplemented!`. `Document::open` loads eagerly, so this does not affect current paths.
- `Id::hashed_alias()` recomputes its hash on every call. This is fine for now but could be cached.
- Old `.chunks_*.yaml` files remain on disk and are ignored.
- `cargo clippy -p markhor_core` has two pre-existing errors, unrelated to this branch: `cache/mod.rs` (`|| true` logic lint) and `permission.rs` (derive `Hash`).
- The `FingerprintKind` trait name and the per-kind uniqueness rules are still open.

## History

| Commits | Summary |
|---|---|
| `255158c` | Simplify `Chunker` trait; return byte ranges; remove `ChunkData` and `Chunk` from `chunking` |
| `1689b8d` | Add `cache` module; rename `Document::cache` to `doc_cache` |
| `183b4da` | Add `Chunker::config_id`; add `CompFingerprint` |
| `7cc6d56` | Outline cache loading and saving |
| `3107110` | Implement chunk cache validation (superseded by `make_valid`) |
| `84cb8d0` | Move chunk cache into `cache/` module |
| `d9e0aaa`, `47ddf0d` | Add `chunked` module; implement `chunks_by_part` (both superseded) |
| `f3ad856`, `3f79eba` | Fix error propagation in `rechunk_part`; rename `validate` to `make_valid` |
| `79a4f72`, `94cde04`, `38852ff` | Experiment with `Chunked`/`ChunkedMut`; contiguous `ChunkCache`; slice-based views (superseded) |
| `c695192` | Move chunked views onto `Text` and `Part`; `TextData`/`PartData` storage; remove `chunked` module |
| `ff2772e`, `219ab03`, `6f9bb08`, `2df7de3` | Add string aliases to extension fingerprints; replace fingerprint downcast types with generics; reduce `Identity` size; add fingerprints for extensions |
| `b800e18` | Rename `Fingerprint` to `Id` |
| `0c578c9`, `d3d7b73`, `4d3c658`, `2030784`, `02ff868`, `b87f5ab`, `4b92c1b` | Rename `ComponentType` to `ComponentKind`; tidy local names; rename type parameter to `T`; rename `config_id`/discriminant to `config_key`/`key`; rename aliases to `hashed_alias`/`lossy_alias`; rename error to `TryFromIdError`; fold `Identity` into `Id` |
| `cdc885f` | Update changes.md |
| `ff15e7a`, `9099b25`, `191b592`, `a2abfae` | Typed chunker IDs in the cache; per-chunker paths and aliases; persist chunk caches to disk; bind caches to chunker IDs |
| `3744837`, `98a52e9`, `dd6bc2a`, `371159a`, `f3100d2`, `7af2f26` | Remove `TextData`/`PartData` from the API; mutable views; chunked text API; read-only chunk access; `ChunkIdx` uses chunker ID |
| `e405164`, `46fa672`, `4185d04`, `8d24980` | Read-only loaded chunks; persist caches on save; retriever uses chunked text; top-k uses new API |
| `355f62b` | Typed embedder IDs for caches |
| `9fcd067` | Remove legacy document chunk API |
| `adf5c90` | Make `ChunkData` public, keep members private |
| `625c5cf` | Update changes.md |
| `8098a00` | Remove legacy document cache (`doc_cache`, `extension_cache`) |
