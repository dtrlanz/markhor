# Document chunk cache and text views (`document-chunking`)

Changes since `1689b8d`, as of `4b92c1b`. The branch is experimental. The new cache module and text views are not yet wired into the existing chunking path, which still uses `Document::chunker_cache`.

## Added

- **`Chunker::config_key()`** (required method). Returns a string that uniquely identifies a chunker's configuration. Implemented by the test chunker and the plaintext chunking extension. Breaking for any out-of-tree `Chunker` implementation.
- **`extension::Id`**, a stable identifier for a component or extension, generic over its kind: `Id<dyn Chunker>`, `Id<dyn ChatModel>`, `Id<dyn EmbeddingModel>`, and `Id<dyn Extension>`. The default `Id` is the umbrella for components.
  - `hashed_alias()` is filesystem-safe and includes a hash, so distinct ids are very unlikely to share one.
  - `lossy_alias()` is readable and may collide, so callers must check before using it as a key.
  - `kind()` returns `Option<ComponentKind>`, `None` for extensions.
  - Conversions: `From<&Comp<T>>`, upcast `From<Id<T>> for Id`, and checked downcast `TryFrom<Id> for Id<T>`, which returns `TryFromIdError`.
  - The `FingerprintKind` trait (exported) supplies each component kind's `COMPONENT_KIND` and `key()`.
- **`library::document::cache` module.**
  - `Cache` holds a per-chunker `ChunkCache` map for one document and stores it under `attachments/<document file name>/`. It exposes `chunks()`, `save()` and `save_and_free()`.
  - Loading and saving are stubs (`todo!`). The cache directory is hard-wired, and the configurable-directory branch is `unimplemented!`.
- **`cache::ChunkCache`**: flat, contiguous `Vec<ChunkData>` plus a per-part range index. `make_valid(text, chunker)` re-chunks only changed parts and keeps embeddings for chunks whose range and hash are unchanged. Chunks of removed parts are dropped. Unit tests cover edits, resizing and part removal.
- **`ChunkData`**: range, hash and embeddings for one chunk.
- **Text model in `document::text`:**
  - `TextData` (owned; stored by `Document`) and `PartData` (owned id and content).
  - `Text<'a, C = ()>` and `Part<'a, C = ()>` are borrowed views. `Text::view()` is `pub(super)`.
  - Chunked forms: `Text<'a, &mut ChunkCache>` provides `chunks`, `part`, `parts` and `parts_mut`. `Part<'a, &[ChunkData]>` and `Part<'a, &mut [ChunkData]>` provide `chunks`, and the mutable form also provides `chunks_mut`. Chunks are returned as `ChunkRef`.
  - `Text::with_chunks` is private. It validates the cache against the current text before building the view, so a chunked view can't exist for stale data.
- `PartData::content_mut()`.

## Changed

- `Document` stores `TextData`. `text()` returns a `Text<'_>` view by value, and `text_mut()` returns `&mut TextData`.
- `Text::parts()` returns an iterator of `Part` views instead of a slice, so indexing such as `parts()[0]` is now `.next()`. Call sites in `markhor` (`import`, `chat`) are updated.
- `Part` no longer derefs to `String`. Use `content()`. `TextData::parts_mut()` invalidates the text hash.
- `Document` field `cache` (the extension cache) is renamed to `doc_cache`. A new `cache: Cache` field holds the chunk cache.
- `library` re-exports `PartData` and `TextData`.
- `ComponentType` is renamed `ComponentKind`, and `Comp::component_type()` is now `Comp::kind()`.
- Chunk cache file names use `hashed_alias()`: `.chunks_<hashed alias>.yaml`.

## Removed (superseded during the branch)

- `document::chunked` (`Chunked`, `ChunkedMut`, `ChunkedInner`, `chunked_text`). Chunked access now lives on `Text` and `Part`.
- The per-part `HashMap` version of `ChunkCache` and its `validate` method, replaced by the flat `make_valid` layout.

## Known gaps

- The existing path (`Document::chunks`, `chunks_mut`, `chunk`, `chunk_mut`, `chunks.rs::Chunks`, `Part::validate_cached_chunks`) still uses `Document::chunker_cache`. It needs to move to the new cache module.
- `TextData::part_data()` exists only for that existing path and can go once it has moved.
- `Cache::chunks()` (disk load) and `Cache::save()` are `todo!`.
- The chunked views are used only by tests, so they produce dead-code warnings until they're wired in.
- Naming is not final: the `FingerprintKind` trait name and the per-kind uniqueness rules in the trait docs are still open.

## Commits

| Commit | Summary |
|---|---|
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
