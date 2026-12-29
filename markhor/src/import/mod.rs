//! Imports a visual document into a folder: runs OCR, stores the original, and writes the
//! recognized text as a document.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

use markhor_core::{
    library::{AccessLibraryError, Document, Folder, NewSource, OnTextConflict, PartBuf},
    ocr::{OcrError, OcrInput, OcrModel, OcrOptions, OcrPage, media_type_from_url},
    permissions::Permission,
};
use thiserror::Error;
use tracing::warn;

#[derive(Debug, Error)]
pub enum ImportError {
    #[error(transparent)]
    Ocr(#[from] OcrError),

    #[error("Library error: {0}")]
    Library(#[from] AccessLibraryError),

    #[error("Failed to download document: {0}")]
    Download(#[from] reqwest::Error),

    #[error("A document named {0} already exists")]
    NameClash(PathBuf),

    #[error("No document name can be derived from the input")]
    UnnamedInput,
}

/// The original file, stored alongside the recognized text.
enum Original {
    File(PathBuf),
    Data(Vec<u8>),
}

/// How the pages returned by OCR are stored as the text of a document.
///
/// Pages are never reflowed. A page break inside a block (paragraph, list, table, or code block)
/// is kept as a break, so the block may render differently from the original page. Running
/// headers and footers, page numbers, hyphenated words split across pages, and multi-column
/// reading order are kept as OCR returned them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PageMode {
    /// Each page becomes its own part, identified by the page's zero-based index. Page boundaries
    /// are recoverable from the part ids. If the text cannot be divided like this, for example
    /// because a code block is not closed at the end of a page, `Milestones` is used instead.
    PartPerPage,
    /// One part. Each page is preceded by a `<milestone unit="page" n="{index}" />` marker, so the
    /// page boundaries are recoverable from the text. The markers remain in the text, including
    /// the text given to chunkers and embedding models. Inside a code block, a marker is literal
    /// text.
    #[default]
    Milestones,
    /// One part with no markers. Pages are joined by blank lines, and page boundaries are lost.
    /// A code block that spans a page break is left unclosed.
    Merged,
}

/// Options for [`import`].
#[derive(Debug, Clone, Default)]
pub struct ImportOptions {
    pub ocr: OcrOptions,
    pub page_mode: PageMode,
    /// Permissions needed to access the imported document. `None` uses the collection default;
    /// `Some(vec![])` makes the document unrestricted.
    pub required_permissions: Option<Vec<Permission>>,
}

/// Recognizes `input` and stores it in `folder` under the input's file name.
///
/// The name is checked before any work is done, and recognition runs before anything is written,
/// so a failed import leaves no files behind.
pub async fn import(
    folder: &Folder,
    input: OcrInput,
    model: &dyn OcrModel,
    options: &ImportOptions,
) -> Result<Document, ImportError> {
    let name = document_name(&input)?;
    let create_error = |e| match e {
        AccessLibraryError::FileAlreadyExists(_) => {
            ImportError::NameClash(folder.path().join(&name))
        }
        e => ImportError::Library(e),
    };
    folder
        .check_new_document(&name)
        .await
        .map_err(create_error)?;
    if options.ocr.include_images {
        folder.check_new_attachments(&name).await?;
    }

    let (output, original) = match input {
        OcrInput::Path(path) => {
            let output = model
                .recognize(OcrInput::Path(path.clone()), &options.ocr)
                .await?;
            (output, Original::File(path))
        }
        OcrInput::Url { url, mime } => {
            let mime = mime.or_else(|| media_type_from_url(&url)).ok_or_else(|| {
                OcrError::UnsupportedInput(format!("cannot infer media type of {url}"))
            })?;
            // The download is both the original and the OCR input, so it is fetched only once.
            let data = reqwest::get(url.as_str())
                .await?
                .error_for_status()?
                .bytes()
                .await?
                .to_vec();
            let output = model
                .recognize(
                    OcrInput::Bytes {
                        data: data.clone(),
                        mime,
                    },
                    &options.ocr,
                )
                .await?;
            (output, Original::Data(data))
        }
        OcrInput::Bytes { .. } => return Err(ImportError::UnnamedInput),
    };

    let created = match &original {
        Original::File(path) => {
            folder
                .create_document(
                    &name,
                    NewSource::CopyFrom(path.clone()),
                    options.required_permissions.as_deref(),
                )
                .await
        }
        Original::Data(data) => {
            folder
                .create_document(
                    &name,
                    NewSource::Bytes(data.as_slice()),
                    options.required_permissions.as_deref(),
                )
                .await
        }
    };
    let mut doc = created.map_err(create_error)?;

    let mut attachments = Vec::new();
    match store_text(&mut doc, output.pages, options.page_mode, &mut attachments).await {
        Ok(()) => Ok(doc),
        Err(e) => {
            doc.discard(&attachments).await;
            Err(e)
        }
    }
}

/// The name a document imported from `input` is given: the file name of a path, or the last
/// segment of a URL.
fn document_name(input: &OcrInput) -> Result<String, ImportError> {
    let name = match input {
        OcrInput::Path(path) => path.file_name().and_then(|n| n.to_str()).map(str::to_owned),
        OcrInput::Url { url, .. } => reqwest::Url::parse(url).ok().and_then(|parsed| {
            parsed
                .path_segments()?
                .last()
                .filter(|segment| !segment.is_empty())
                .map(str::to_owned)
        }),
        OcrInput::Bytes { .. } => None,
    };
    name.ok_or(ImportError::UnnamedInput)
}

/// Writes the pages of `doc` as text laid out according to `mode`, stores their images as
/// attachments, and saves the document.
///
/// Every attachment written is pushed to `attachments`, so the caller can remove them on failure.
async fn store_text(
    doc: &mut Document,
    pages: Vec<OcrPage>,
    mode: PageMode,
    attachments: &mut Vec<PathBuf>,
) -> Result<(), ImportError> {
    let mut names = HashSet::new();
    let mut contents = Vec::with_capacity(pages.len());
    for page in pages {
        let mut markdown = page.markdown;
        for image in page.images {
            let Some(data) = image.data else { continue };
            // Image ids are only unique within a page, so the page index is part of the name.
            let name = attachment_name(&format!("{}-{}", page.index, image.id), &mut names);
            let rel = doc.write_attachment(&name, &data).await?;
            markdown = rewrite_image_link(&markdown, &image.id, &link_to(&rel));
            attachments.push(rel);
        }
        contents.push((page.index, markdown));
    }

    let mut text = doc.text_mut().await?;
    match mode {
        PageMode::PartPerPage => {
            let parts = contents
                .iter()
                .map(|(index, markdown)| PartBuf::new(index.to_string(), markdown));
            if let Err(e) = text.set_parts(parts) {
                // Do not lose the recognized text over this
                warn!("Storing pages with page markers instead of as parts: {e}");
                text.set_text(with_page_markers(&contents));
            }
        }
        PageMode::Milestones => text.set_text(with_page_markers(&contents)),
        PageMode::Merged => {
            let pages = contents.iter().map(|(_, markdown)| markdown.trim());
            let pages: Vec<_> = pages.filter(|page| !page.is_empty()).collect();
            text.set_text(pages.join("\n\n"));
        }
    }
    doc.save(OnTextConflict::Fail).await?;
    Ok(())
}

/// Joins pages, given by their index and text, with a marker before each of them.
fn with_page_markers(pages: &[(u32, String)]) -> String {
    let pages = pages.iter().map(|(index, markdown)| {
        // The blank lines keep a page break from joining the blocks on either side of it.
        let markdown = markdown.trim();
        format!("<milestone unit=\"page\" n=\"{index}\" />\n\n{markdown}")
    });
    pages.collect::<Vec<_>>().join("\n\n")
}

/// Turns `name` into a valid file name that is not in `names` yet, and adds it to them in lowercase.
fn attachment_name(name: &str, names: &mut HashSet<String>) -> String {
    let is_invalid = |c: char| c.is_control() || r#"\/:*?"<>|"#.contains(c);
    let name = name.replace(is_invalid, "_");
    // Windows ignores these at the end
    let name = name.trim_end_matches(['.', ' ']);
    let (stem, extension) = match name.rsplit_once('.') {
        Some((stem, extension)) => (stem, format!(".{extension}")),
        None => (name, String::new()),
    };
    let numbered = (2..).map(|n| format!("{stem}-{n}{extension}"));
    std::iter::once(name.to_string())
        .chain(numbered)
        .find(|name| names.insert(name.to_lowercase()))
        .expect("there are finitely many names")
}

/// Formats a path relative to the document's directory as a link target.
fn link_to(rel: &Path) -> String {
    rel.components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// Points the image link for `id` at `target`.
///
/// The target is written as a `<…>` link destination, which may contain spaces and parentheses.
/// Backslashes and angle brackets in the target are escaped.
// FIXME: This seems hacky and brittle.
fn rewrite_image_link(markdown: &str, id: &str, target: &str) -> String {
    let mut destination = String::from("<");
    for c in target.chars() {
        if matches!(c, '\\' | '<' | '>') {
            destination.push('\\');
        }
        destination.push(c);
    }
    destination.push('>');
    markdown.replace(&format!("]({id})"), &format!("]({destination})"))
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use markhor_core::{
        library::Collection,
        markdown::{ToMarkdown, WITH_MILESTONES},
        ocr::{OcrImage, OcrOutput},
    };
    use mime::Mime;
    use tempfile::TempDir;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    use super::*;

    // Mirror the layout constants used by `markhor_core::library`.
    const ATTACHMENTS_DIR: &str = "scan_files";
    const SIDECAR_EXTENSION: &str = "md";

    /// Returns fixed pages for any document, or fails if `fail` is set.
    struct FixedOcr {
        pages: Vec<OcrPage>,
        fail: bool,
    }

    #[async_trait]
    impl OcrModel for FixedOcr {
        fn model_id(&self) -> &str {
            "test-fixed"
        }

        fn supports(&self, _mime: &Mime) -> bool {
            true
        }

        async fn recognize_bytes(
            &self,
            _data: &[u8],
            _mime: &Mime,
            _options: &OcrOptions,
        ) -> Result<OcrOutput, OcrError> {
            if self.fail {
                return Err(OcrError::Provider {
                    retryable: false,
                    source: "model unavailable".into(),
                });
            }
            Ok(OcrOutput {
                pages: self.pages.clone(),
                model_id: self.model_id().to_owned(),
                usage: None,
            })
        }
    }

    fn page(index: u32, markdown: &str) -> OcrPage {
        OcrPage {
            index,
            markdown: markdown.into(),
            images: vec![],
        }
    }

    fn two_page_model() -> FixedOcr {
        FixedOcr {
            pages: vec![page(0, "page one"), page(1, "page two")],
            fail: false,
        }
    }

    /// An empty collection. The temporary directory is returned so it lives as long as the test.
    async fn collection() -> (TempDir, Collection) {
        let dir = tempfile::tempdir().unwrap();
        let collection = Collection::open(dir.path()).await.unwrap();
        (dir, collection)
    }

    /// Writes a source file named `name` in a new temporary directory.
    fn source(name: &str, data: &[u8]) -> (TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        std::fs::write(&path, data).unwrap();
        (dir, path)
    }

    fn image(id: &str, data: &[u8]) -> OcrImage {
        OcrImage {
            id: id.into(),
            mime: Some(mime::IMAGE_JPEG),
            data: Some(data.to_vec()),
        }
    }

    fn with_images() -> ImportOptions {
        ImportOptions {
            ocr: OcrOptions {
                include_images: true,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn import_uses_collection_default_unless_permissions_are_given() {
        use markhor_core::permissions::{ON_DEVICE, PUBLIC, Restricted};

        let (_collection_dir, collection) = collection().await;
        let cases = [
            ("default.png", None),
            ("public.png", Some(vec![PUBLIC])),
            ("open.png", Some(vec![])),
        ];
        for (name, required_permissions) in cases {
            let (_src_dir, src) = source(name, b"png-bytes");
            let options = ImportOptions {
                required_permissions,
                ..Default::default()
            };
            import(
                &collection.root(),
                OcrInput::Path(src),
                &two_page_model(),
                &options,
            )
            .await
            .unwrap();
        }

        let reopen = |name: &'static str| collection.document(name);
        assert_eq!(
            reopen("default.png").await.unwrap().permissions_required(),
            &[ON_DEVICE]
        );
        assert_eq!(
            reopen("public.png").await.unwrap().permissions_required(),
            &[PUBLIC]
        );
        assert!(
            reopen("open.png")
                .await
                .unwrap()
                .permissions_required()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn local_file_is_copied_and_each_page_becomes_a_part() {
        let (_collection_dir, collection) = collection().await;
        let (_src_dir, src) = source("scan.png", b"png-bytes");

        import(
            &collection.root(),
            OcrInput::Path(src),
            &two_page_model(),
            &ImportOptions {
                page_mode: PageMode::PartPerPage,
                ..Default::default()
            },
        )
        .await
        .unwrap();

        // The original is copied into the collection and its metadata is stored next to it.
        assert_eq!(
            std::fs::read(collection.path().join("scan.png")).unwrap(),
            b"png-bytes"
        );
        assert!(
            collection
                .path()
                .join("scan.png")
                .with_extension(SIDECAR_EXTENSION)
                .is_file()
        );

        // Reopening from disk must yield the same parts, not one part holding raw milestones.
        let reopened = collection.document("scan.png").await.unwrap();
        assert_eq!(reopened.mime(), mime::IMAGE_PNG);
        let contents: Vec<&str> = reopened
            .text()
            .await
            .unwrap()
            .parts()
            .map(|part| part.content())
            .collect();
        assert_eq!(contents, ["page one", "page two"]);
    }

    #[tokio::test]
    async fn default_import_marks_each_page_in_one_part() {
        let (_collection_dir, collection) = collection().await;
        let (_src_dir, src) = source("scan.png", b"png-bytes");

        import(
            &collection.root(),
            OcrInput::Path(src),
            &two_page_model(),
            &ImportOptions::default(),
        )
        .await
        .unwrap();

        let reopened = collection.document("scan.png").await.unwrap();
        let text = reopened.text().await.unwrap();
        let parts: Vec<_> = text.parts().collect();
        assert_eq!(parts.len(), 1);
        assert_eq!(
            parts[0].content(),
            "<milestone unit=\"page\" n=\"0\" />\n\npage one\n\n<milestone unit=\"page\" n=\"1\" />\n\npage two"
        );
    }

    #[tokio::test]
    async fn page_markers_do_not_join_blocks_across_pages() {
        let (_collection_dir, collection) = collection().await;
        let (_src_dir, src) = source("scan.png", b"png-bytes");
        let model = FixedOcr {
            pages: vec![page(0, "First paragraph."), page(1, "Second paragraph.")],
            fail: false,
        };

        import(
            &collection.root(),
            OcrInput::Path(src),
            &model,
            &ImportOptions::default(),
        )
        .await
        .unwrap();

        let reopened = collection.document("scan.png").await.unwrap();
        let text = reopened.text().await.unwrap();
        let html = text
            .parts()
            .next()
            .unwrap()
            .content()
            .to_markdown(WITH_MILESTONES)
            .to_html();
        assert!(html.contains("<p>First paragraph.</p>"), "{html}");
        assert!(html.contains("<p>Second paragraph.</p>"), "{html}");
    }

    #[tokio::test]
    async fn merged_pages_are_joined_by_blank_lines_and_empty_pages_are_skipped() {
        let (_collection_dir, collection) = collection().await;
        let (_src_dir, src) = source("scan.png", b"png-bytes");
        let model = FixedOcr {
            pages: vec![page(0, "page one\n"), page(1, "  \n"), page(2, "page two")],
            fail: false,
        };
        let options = ImportOptions {
            page_mode: PageMode::Merged,
            ..Default::default()
        };

        import(&collection.root(), OcrInput::Path(src), &model, &options)
            .await
            .unwrap();

        let reopened = collection.document("scan.png").await.unwrap();
        let text = reopened.text().await.unwrap();
        let parts: Vec<_> = text.parts().collect();
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].content(), "page one\n\npage two");
    }

    #[tokio::test]
    async fn image_links_resolve_to_stored_attachments() {
        let (_collection_dir, collection) = collection().await;
        let (_src_dir, src) = source("scan.png", b"png-bytes");
        let model = FixedOcr {
            pages: vec![OcrPage {
                index: 0,
                markdown: "text ![img-0.jpeg](img-0.jpeg)".into(),
                images: vec![image("img-0.jpeg", b"jpeg-bytes")],
            }],
            fail: false,
        };

        import(
            &collection.root(),
            OcrInput::Path(src),
            &model,
            &with_images(),
        )
        .await
        .unwrap();

        // Links are relative to the sidecar, which sits next to the document. Whatever target the
        // link is rewritten to, it must resolve to the stored image.
        let text = collection.document("scan.png").await.unwrap();
        let markdown = text
            .text()
            .await
            .unwrap()
            .parts()
            .next()
            .unwrap()
            .content()
            .to_owned();
        let destinations = image_destinations(&markdown);
        assert_eq!(destinations.len(), 1);
        assert_eq!(
            std::fs::read(collection.path().join(&destinations[0])).unwrap(),
            b"jpeg-bytes"
        );
    }

    #[tokio::test]
    async fn name_clash_is_an_error_and_keeps_existing_document() {
        let (_collection_dir, collection) = collection().await;
        let (_first_dir, first) = source("scan.png", b"first");
        let (_second_dir, second) = source("scan.png", b"second");

        import(
            &collection.root(),
            OcrInput::Path(first),
            &two_page_model(),
            &ImportOptions::default(),
        )
        .await
        .unwrap();

        let err = import(
            &collection.root(),
            OcrInput::Path(second),
            &two_page_model(),
            &ImportOptions::default(),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, ImportError::NameClash(_)), "{err}");
        assert_eq!(
            std::fs::read(collection.path().join("scan.png")).unwrap(),
            b"first"
        );
    }

    #[tokio::test]
    async fn ocr_is_not_run_if_metadata_cannot_be_stored() {
        let (_collection_dir, collection) = collection().await;
        std::fs::write(collection.path().join("scan.md"), "my note").unwrap();
        std::fs::write(collection.path().join("scan.png.md"), "another note").unwrap();
        let (_src_dir, src) = source("scan.png", b"png-bytes");
        // If this model were called, the error would be `ImportError::Ocr`.
        let model = FixedOcr {
            pages: vec![],
            fail: true,
        };

        let err = import(
            &collection.root(),
            OcrInput::Path(src),
            &model,
            &ImportOptions::default(),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(
                err,
                ImportError::Library(AccessLibraryError::SidecarNamesTaken(_))
            ),
            "{err}"
        );
    }

    #[tokio::test]
    async fn failed_ocr_leaves_no_files_behind() {
        let (_collection_dir, collection) = collection().await;
        let (_src_dir, src) = source("scan.png", b"png-bytes");
        let model = FixedOcr {
            pages: vec![],
            fail: true,
        };

        let err = import(
            &collection.root(),
            OcrInput::Path(src),
            &model,
            &ImportOptions::default(),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, ImportError::Ocr(_)), "{err}");

        assert!(!collection.path().join("scan.png").exists());
        assert!(
            !collection
                .path()
                .join("scan.png")
                .with_extension(SIDECAR_EXTENSION)
                .exists()
        );
        assert!(!collection.path().join(ATTACHMENTS_DIR).exists());
    }

    #[tokio::test]
    async fn failed_attachment_write_removes_the_imported_document() {
        let (_collection_dir, collection) = collection().await;
        let (_src_dir, src) = source("scan.png", b"png-bytes");
        // The first image is stored, but the name of the second is too long for a file.
        let long_id = "x".repeat(300);
        let model = FixedOcr {
            pages: vec![OcrPage {
                index: 0,
                markdown: "text".into(),
                images: vec![
                    image("img-0.jpeg", b"jpeg-bytes"),
                    image(&long_id, b"jpeg-bytes"),
                ],
            }],
            fail: false,
        };

        let err = import(
            &collection.root(),
            OcrInput::Path(src),
            &model,
            &with_images(),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, ImportError::Library(AccessLibraryError::Io(_))),
            "{err}"
        );
        assert_eq!(std::fs::read_dir(collection.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn ocr_is_not_run_if_images_cannot_be_stored() {
        let (_collection_dir, collection) = collection().await;
        std::fs::create_dir(collection.path().join("scan_files")).unwrap();
        std::fs::create_dir(collection.path().join("scan.png_files")).unwrap();
        let (_src_dir, src) = source("scan.png", b"png-bytes");
        // If this model were called, the error would be `ImportError::Ocr`.
        let model = FixedOcr {
            pages: vec![],
            fail: true,
        };

        let err = import(
            &collection.root(),
            OcrInput::Path(src),
            &model,
            &with_images(),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(
                err,
                ImportError::Library(AccessLibraryError::AttachmentNamesTaken(_))
            ),
            "{err}"
        );
    }

    /// The destinations of the images in `markdown`, as CommonMark parses them.
    fn image_destinations(markdown: &str) -> Vec<String> {
        pulldown_cmark::Parser::new_ext(markdown, WITH_MILESTONES.md_options)
            .filter_map(|event| match event {
                pulldown_cmark::Event::Start(pulldown_cmark::Tag::Image { dest_url, .. }) => {
                    Some(dest_url.into_string())
                }
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn image_ids_repeated_across_pages_get_distinct_attachments() {
        let (_collection_dir, collection) = collection().await;
        let (_src_dir, src) = source("scan.png", b"png-bytes");
        let model = FixedOcr {
            pages: vec![
                OcrPage {
                    index: 0,
                    markdown: "![img-0.jpeg](img-0.jpeg)".into(),
                    images: vec![image("img-0.jpeg", b"first")],
                },
                OcrPage {
                    index: 1,
                    markdown: "![img-0.jpeg](img-0.jpeg)".into(),
                    images: vec![image("img-0.jpeg", b"second")],
                },
            ],
            fail: false,
        };

        import(
            &collection.root(),
            OcrInput::Path(src),
            &model,
            &with_images(),
        )
        .await
        .unwrap();

        let reopened = collection.document("scan.png").await.unwrap();
        let text = reopened.text().await.unwrap();
        let targets = image_destinations(text.parts().next().unwrap().content());
        assert_eq!(targets.len(), 2);
        assert_eq!(
            std::fs::read(collection.path().join(&targets[0])).unwrap(),
            b"first"
        );
        assert_eq!(
            std::fs::read(collection.path().join(&targets[1])).unwrap(),
            b"second"
        );
    }

    #[tokio::test]
    async fn names_with_spaces_resolve_to_their_attachments() {
        let (_collection_dir, collection) = collection().await;
        let (_src_dir, src) = source("my scan.png", b"png-bytes");
        let model = FixedOcr {
            pages: vec![OcrPage {
                index: 0,
                markdown: "![img 0.jpeg](img 0.jpeg)".into(),
                images: vec![image("img 0.jpeg", b"jpeg-bytes")],
            }],
            fail: false,
        };

        import(
            &collection.root(),
            OcrInput::Path(src),
            &model,
            &with_images(),
        )
        .await
        .unwrap();

        let reopened = collection.document("my scan.png").await.unwrap();
        let text = reopened.text().await.unwrap();
        let target = image_destinations(text.parts().next().unwrap().content());
        assert_eq!(target.len(), 1);
        assert_eq!(
            std::fs::read(collection.path().join(&target[0])).unwrap(),
            b"jpeg-bytes"
        );
    }

    #[tokio::test]
    async fn url_is_downloaded_once_and_the_download_is_stored() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"png-bytes"))
            .expect(1)
            .mount(&server)
            .await;

        let (_collection_dir, collection) = collection().await;
        let input = OcrInput::Url {
            url: format!("{}/files/scan.png", server.uri()),
            mime: None,
        };

        import(
            &collection.root(),
            input,
            &two_page_model(),
            &ImportOptions::default(),
        )
        .await
        .unwrap();

        // The mock enforces a single download when the server is dropped.
        assert_eq!(
            std::fs::read(collection.path().join("scan.png")).unwrap(),
            b"png-bytes"
        );
    }

    #[tokio::test]
    async fn pages_that_cannot_be_divided_are_stored_with_page_markers() {
        let unclosed = "Some text\n\n```\ncode";
        for pages in [
            vec![page(0, unclosed), page(1, "more")],
            // The same page twice
            vec![page(0, "text"), page(0, "more")],
        ] {
            let (_collection_dir, collection) = collection().await;
            let (_src_dir, src) = source("scan.png", b"png-bytes");
            let contents: Vec<_> = pages.iter().map(|p| p.markdown.clone()).collect();
            let model = FixedOcr { pages, fail: false };
            let options = ImportOptions {
                page_mode: PageMode::PartPerPage,
                ..Default::default()
            };
            import(&collection.root(), OcrInput::Path(src), &model, &options)
                .await
                .unwrap();

            let reopened = collection.document("scan.png").await.unwrap();
            let text = reopened.text().await.unwrap();
            let parts: Vec<_> = text.parts().collect();
            assert_eq!(parts.len(), 1);
            for content in contents {
                assert!(parts[0].content().contains(&content));
            }
            assert_eq!(parts[0].content().matches("unit=\"page\"").count(), 2);
        }
    }

    #[tokio::test]
    async fn images_with_unusual_ids_are_stored() {
        let (_collection_dir, collection) = collection().await;
        let (_src_dir, src) = source("scan.png", b"png-bytes");
        let ids = [
            "a.png",
            "a.png",
            "A.png",
            "x/a.png",
            "x:a.png",
            "/../../b.png",
            "...",
        ];
        let model = FixedOcr {
            pages: vec![OcrPage {
                index: 0,
                markdown: "![](x/a.png)".into(),
                images: ids.iter().map(|id| image(id, id.as_bytes())).collect(),
            }],
            fail: false,
        };
        import(
            &collection.root(),
            OcrInput::Path(src),
            &model,
            &with_images(),
        )
        .await
        .unwrap();

        let dir = collection.path().join(ATTACHMENTS_DIR);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), ids.len());
        let reopened = collection.document("scan.png").await.unwrap();
        let text = reopened.text().await.unwrap();
        let targets = image_destinations(text.parts().next().unwrap().content());
        assert_eq!(
            std::fs::read(collection.path().join(&targets[0])).unwrap(),
            b"x/a.png"
        );
    }
}
