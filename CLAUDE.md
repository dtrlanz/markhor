# CLAUDE.md

Markhor is an alpha Rust workspace (edition 2024) for Markdown-based knowledge management with AI models. Every version has breaking changes, so APIs may be changed freely.

## Commands

```
cargo build
cargo test --workspace                    # no API keys needed
cargo test -p markhor_core                # one crate
cargo test -p markhor_core provide        # tests matching a substring
cargo test -p markhor_core dependencies::provide::tests::derive_provide -- --exact

cargo run -p markhor_cli -- init          # also: chat, import, move, copy (see cli/README.md)
cargo run -p markhor_chat_sim -- --seed 1 # chat UI against a scripted model, no API keys
```

- The `markhor` binary is in package `markhor_cli`. The `markhor` package is a library.
- Tests marked `#[ignore]` in `extensions/` and `markhor/tests/` call live, paid APIs and need provider keys. Don't run them unless asked. The ignored tests in `core/src/dependencies/session.rs` await a dependency tracking redesign.
- There is no CI and no lint or format config. `cargo clippy --workspace --all-targets` passes but prints many existing warnings, and a few files are not `cargo fmt` clean.

## Workspace

Directory and package names differ:

| Directory | Package | Role |
|---|---|---|
| `core/` | `markhor_core` | Domain layer: library, chat/embedding/OCR/chunker traits, permissions, dependency injection |
| `core_derive/` | `markhor_core_derive` | `#[derive(Provide)]` |
| `extensions/` | `markhor_extensions` | Model clients (`google`, `anthropic`, `openai`, `mistral`) and the plain-text chunker |
| `markhor/` | `markhor` | Application layer: `agent`, `user`, `chat::Simple`, `import` |
| `cli/` | `markhor_cli` | `markhor` binary and terminal chat UI library |
| `cli/sim/` | `markhor_chat_sim` | Development simulator |
| `util/` | `markhor_util` | Placeholder |

Dependencies point one way: `markhor_cli` → `markhor` → `markhor_extensions` → `markhor_core` → `markhor_core_derive`.

The version is set in the root `Cargo.toml`, both under `[workspace.package]` and in the pinned `[workspace.dependencies]` entries. `markhor/Cargo.toml` sets its own version.

## Architecture

**Extensions and sessions.** An `Extension` has factory methods (`chat_models`, `chunkers`, `ocr_models`, ...) that return boxed components. `Session` (`core/src/dependencies/session.rs`) is the IoC container holding API keys, extensions and documents:

- `session.add_extension::<Config, Ext>(config, ...)` builds `Ext` through `BuildFrom<Config>`. Its `Requirements` (such as API keys) are resolved from the session, and one instance is created per matching set of requirements.
- `session.resolve::<T>()` works for any `T: Provide`. Components are normally resolved as `Comp<dyn ChatModel>` etc. `Comp` derefs to the component, keeps its extension alive and marks it as in use.
- Use `#[provide(crate = "crate")]` when deriving `Provide` inside `markhor_core`. The derive's `sort_by_key` and `sort_by_field` are not implemented.
- `extension::Id<dyn Chunker>` etc. are typed component IDs. Use `hashed_alias()` for a stable, filesystem-safe key. `lossy_alias()` is readable but can collide.

**Permissions** run through all of the above. `Restricted` resources declare required permissions and `Authorized` actors declare granted ones. `ON_DEVICE` entails `NOT_USED_FOR_TRAINING`, which entails `PUBLIC`.

- Every `X_API_KEY` environment variable needs a matching `X_API_KEY_PERMISSIONS`, or `add_api_keys_from_env` fails.
- Opening a document that needs more than the session currently requires of its actors gives `ElevationRequired`. `Session::require_permissions` raises the requirement, which never goes back down. It drops unused keys and extensions that fall short, and fails if one in use does.
- Unknown permission names in metadata are errors, so that a restriction is never silently lost. Preserve this.

**Library** (`core/src/library/`) is the on-disk knowledge base:

- A collection is a directory containing `.markhor/`. Collections can't be nested. `Collection::open` takes the collection directory itself, while `Folder::open` accepts any folder within one.
- All metadata is optional and only what was chosen explicitly is stored. `DocumentMetadata` holds what is stored, while `Document::mime` and `permissions_required` fill in the defaults. Never change front matter or formatting beyond the fields that changed.
- Markdown documents keep YAML metadata in the source file. Other formats use a Markdown sidecar: `foo.md` for `foo.pdf`, or `foo.pdf.md` if that name is taken. `sidecar_for: pdf` marks a file as a sidecar, and `text: source|sidecar` says which file holds the text (e.g. OCR output for a PDF is in the sidecar). Never modify or delete a `.md` file without checking that it is the document's own sidecar (`core/src/library/document/sidecar.rs`).
- Attachments, such as images extracted by OCR, are in a directory next to the document that its metadata names: `attachments: foo_files`, or `foo.pdf_files` if that name was taken. Only this field makes a directory an attachments directory, which listings leave out.
- Text can be divided into parts, such as the sheets of a spreadsheet, by markers in the file: `<milestone unit="part" n="..."/>`. The metadata field `doc_parts` gives the unit, which must not occur in the content of the parts. Without this field, the text is not divided.
- `Document::chunked_text(&chunker)` re-chunks the text if it has changed and keeps the embeddings of chunks whose text is still there. Caches are stored per chunker as `.markhor/cache/<document path>/<alias>.json`, or only kept in memory if the collection has no `.markhor/`.

**Chat** is built around `Group`, a shared message thread. `User` (wrapping a `ChatUi`) and `Agent` (wrapping a `ChatModel`) join as members and react to its events. `chat::Simple` connects one of each. Streaming, reasoning and tool-call events are defined but not yet emitted.

## Conventions

- Encode invariants in types rather than runtime checks where it doesn't make types needlessly complicated. For example, if an `Option` field is present only for one variant of another field, consider making the struct an enum.
- Use red/green TDD where appropriate. Cover expected behavior, edge cases and errors, but don't write tests that repeat the implementation or codify design choices the user didn't specify. For critical tests (bugs etc.) that only failed for lack of an implementation, trigger the failure another way to prove the test works.
- Put unit tests inline, and integration tests in a crate's own `tests/`. The root `tests/` directory is never compiled. In core, reuse `FixedSizeChunkerExtension` and `MockEmbedderExtension` instead of writing new mocks.
- Libraries use `thiserror` enums. The CLI uses `anyhow`.
- When work touches an existing `todo!()` or `unimplemented!()`, finish that path rather than adding a parallel one.
- Don't read, print or commit `.env`.
