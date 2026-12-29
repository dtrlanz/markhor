# markhor (CLI)

The `markhor` binary is the user-facing command-line interface. It lives in the
`markhor_cli` package, which also holds the terminal UI library.

## Setup

Set the API keys in the environment or in a `.env` file in the directory you run
the binary from. Only the keys for the commands you use are needed.

```
GOOGLE_API_KEY=<your key>
GOOGLE_API_KEY_PERMISSIONS=public                     # for `chat`
MISTRAL_API_KEY=<your key>
MISTRAL_API_KEY_PERMISSIONS=not-used-for-training     # for `import`
```

The `*_API_KEY_PERMISSIONS` variables indicate the permissions granted to the
API key.

## Usage

```
cargo run -p markhor_cli -- --help
cargo run -p markhor_cli -- init
cargo run -p markhor_cli -- chat
cargo run -p markhor_cli -- chat --model gemma-4-31b-it
cargo run -p markhor_cli -- chat --folder notes
cargo run -p markhor_cli -- import scan.pdf
cargo run -p markhor_cli -- import https://example.com/report.pdf --folder notes
cargo run -p markhor_cli -- import scan.pdf --pages 0,1 --no-images
cargo run -p markhor_cli -- move scan.pdf reports/2024.pdf --update-links
cargo run -p markhor_cli -- copy scan.pdf reports/2024.pdf
```

### `init`

Creates a collection in the current folder, with its `.markhor` config directory.
It is an error if the folder is already a collection, or is inside one. Nothing is
changed in that case.

### `chat`

A terminal chat with a model served by the Gemini API. Without `--model`,
`gemini-flash-lite-latest` is used. With `--model`, that exact model id is used.

- `--folder` is the folder to chat in. It defaults to the current directory. Paths
  given to `/read` are relative to it.
- `/help` lists the available commands.
- `/exit` ends the chat.

Ctrl-C or end of input also ends the chat. Any other input, including unknown
`/names`, is sent to the model as a message.

### `import`

Imports a visual document (PDF, image, or another format Mistral OCR accepts)
into a folder of a Markhor collection. The text is recognized with Mistral OCR and
stored as one part of the new document. The original file is copied into the
folder.

- `<INPUT>` is a local file or an `http(s)` URL. URLs are downloaded once and
  stored with the document.
- `--folder` is the folder to import into. It defaults to the current directory.
- `--pages` takes zero-based page numbers. It defaults to all pages.
- `--no-images` does not store the images found in the document. By default they
  are stored as attachments. Without them, image links in the text are left as
  the OCR output wrote them and point at nothing.
- `--page-mode` chooses how pages are laid out in the text:
  - `milestones` (default): each page starts with a
    `<milestone unit="page" n="{index}" />` marker, where `n` is the zero-based
    page index. The markers stay in the text, including what chunkers and
    embedding models see.
  - `parts`: each page becomes its own part. If the text cannot be divided like this, for
    example because a code block is not closed at the end of a page, `milestones` is used
    instead.
  - `merged`: pages are joined by blank lines, with no markers. Page boundaries
    are lost.
- `--access` sets the access level of the new document in terms of permissions
    required to access it.

  In every mode, a page break inside a paragraph, list, table, or code block is
  kept, so that block may render differently from the original page.

On success the path of the new document, relative to the collection, is printed.
The recognized text and metadata of `scan.pdf` are stored next to it in `scan.md`,
or in `scan.pdf.md` if that name is taken. Images are stored in `scan_files`, or in
`scan.pdf_files` if that name is taken.

An existing document with the same name is an error, and so is having no name left for
the metadata or the images. In any of these cases nothing is changed.

### `move`

Moves or renames a document within its collection. The second path is the new path of
the document, or an existing folder to move it into.

- The metadata, attachments and cache of the document are moved along with it. The
  attachments directory keeps its name, so links to the images stay valid.
- Nothing is ever overwritten. If a name is taken, nothing is moved.
- The file extension cannot be changed.
- Links that no longer lead to the same file are listed. This includes relative links in
  the moved document, and wiki links like `[[note]]` if there are now several documents
  with that name.

With `--update-links`, these links are updated in all documents of the collection. Only
their targets are changed.

- Markdown and wiki links are covered, but not HTML. Links in the metadata are only
  listed.
- A wiki link means the file with exactly that path from the root of the collection, or
  else the only file whose path ends that way. If there are several, the link is listed,
  but left alone.
- The attachments directory is renamed with the document if it was named after it. It
  keeps its name if another document uses it too, or if something still needs the old
  name, such as an HTML image in the document.
- If another document cannot be changed, it is listed, and the others are still updated.

A folder that is not in a collection counts as a collection of its own, so documents can
only be moved to folders inside it. Use `init` in a parent folder to change that.

### `copy`

Copies a document within its collection. The second path is the path of the copy, or an
existing folder to copy the document into.

- The metadata, attachments and cache of the document are copied along with it. The copy
  gets an attachments directory of its own, which is usually named after it.
- Links in the copy are adjusted so that they lead to the same files, or to the new ones
  if they are part of the copy. HTML and links in the metadata are not adjusted.
- Nothing is ever overwritten. If a name is taken, nothing is copied.
- The file extension cannot be changed.
- Other documents are not changed. If wiki links like `[[note]]` in them no longer lead
  to the same file because there are now several with that name, they are listed. With
  `--update-links`, they are updated as in `move`.

## Logging

Logs go to stderr. Set `RUST_LOG` to change the level (default `warn`).

## Simulator

`markhor_chat_sim` (in `cli/sim`) is an unpublished development tool that runs
the chat UI against a scripted model, with injected latency and failures:

```
cargo run -p markhor_chat_sim -- --seed 1
```
