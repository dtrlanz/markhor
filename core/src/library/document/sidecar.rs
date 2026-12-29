//! Sidecars are Markdown files that hold the metadata, and optionally the text, of a document whose
//! source file cannot hold them itself.
//!
//! The sidecar of `foo.pdf` is `foo.md`, or `foo.pdf.md` if that name was taken. Since people use
//! such names for their own files, a file only counts as a sidecar if its metadata says so. Anything
//! else must never be modified.

use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use serde_yaml_ng::{Mapping, Value};
use tokio::fs;

use super::{DocumentMetadata, read_metadata_header};
use crate::library::{AccessLibraryError, SIDECAR_EXTENSION};

/// The metadata field that makes a file a sidecar.
const LINK_FIELD: &str = "sidecar_for";
const TEXT_FIELD: &str = "text";

/// Where the text of a document with a sidecar is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TextLocation {
    /// In the source file, which must be UTF-8.
    Source,
    /// In the sidecar, after the metadata.
    Sidecar,
}

/// On-disk form of the metadata in a sidecar, used when writing.
#[derive(Serialize)]
pub(super) struct SidecarMetadata<'a> {
    sidecar_for: &'a str,
    text: TextLocation,
    #[serde(flatten)]
    metadata: &'a DocumentMetadata,
}

impl<'a> SidecarMetadata<'a> {
    pub fn new(source: &'a Path, text: TextLocation, metadata: &'a DocumentMetadata) -> Self {
        Self {
            sidecar_for: source
                .extension()
                .and_then(OsStr::to_str)
                .unwrap_or_default(),
            text,
            metadata,
        }
    }
}

/// A sidecar found on disk.
pub(super) struct Sidecar {
    pub path: PathBuf,
    pub text: TextLocation,
    /// The metadata without the fields that are specific to sidecars.
    pub metadata: Value,
}

/// The names a sidecar of `source` may have, in order of preference. There are at most two.
pub(super) fn candidates(source: &Path) -> Vec<PathBuf> {
    let mut candidates = vec![
        source.with_extension(SIDECAR_EXTENSION),
        source.with_added_extension(SIDECAR_EXTENSION),
    ];
    // Both are the same if the source has no extension
    candidates.dedup();
    // `foo.pdf.md` belongs to `foo.pdf`, so it cannot be used for `foo.pdf.pdf`
    let extension = source.extension().and_then(OsStr::to_str);
    let extension = extension.unwrap_or_default();
    candidates.retain(|path| is_same_source(&source_path(path, extension), source));
    candidates
}

/// Returns the source file of the sidecar at `path` that declares `extension`.
///
/// This alone decides which files belong together. `foo.docx.md` declaring `docx` belongs to
/// `foo.docx`, never to `foo.docx.docx`.
fn source_path(path: &Path, extension: &str) -> PathBuf {
    let base = path.with_extension("");
    if extension.is_empty() || has_extension(&base, extension) {
        base
    } else {
        base.with_added_extension(extension)
    }
}

fn has_extension(path: &Path, extension: &str) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case(extension))
}

/// Compares paths, ignoring the case of the extension.
fn is_same_source(a: &Path, b: &Path) -> bool {
    a.with_extension("") == b.with_extension("")
        && match (a.extension(), b.extension()) {
            (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
            (a, b) => a == b,
        }
}

fn invalid(path: &Path, reason: impl ToString) -> AccessLibraryError {
    AccessLibraryError::InvalidMetadata {
        path: path.to_path_buf(),
        reason: reason.to_string(),
    }
}

/// If `metadata`, read from the file at `path`, declares that file to be a sidecar, returns the
/// path of its source.
pub(super) fn declared_source(
    path: &Path,
    metadata: &Value,
) -> Result<Option<PathBuf>, AccessLibraryError> {
    if !has_extension(path, SIDECAR_EXTENSION) {
        return Ok(None);
    }
    let Some(extension) = metadata.get(LINK_FIELD) else {
        return Ok(None);
    };
    match extension.as_str() {
        Some(extension) if !extension.contains(['.', '/', '\\']) => {
            Ok(Some(source_path(path, extension)))
        }
        _ => Err(invalid(
            path,
            format!("`{LINK_FIELD}` must be a file extension without a dot, as text"),
        )),
    }
}

/// Returns the metadata of the file at `path` if that is a sidecar of `source`.
///
/// Fails if the file has metadata that cannot be read, since it may be a sidecar with restrictions
/// that would otherwise be ignored.
async fn read_metadata(path: &Path, source: &Path) -> Result<Option<Mapping>, AccessLibraryError> {
    let metadata = match read_metadata_header(path).await {
        Ok(metadata) => metadata.map_err(|e| invalid(path, e))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => return Err(invalid(path, e)),
        Err(_) if fs::metadata(path).await.is_ok_and(|m| m.is_dir()) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    match declared_source(path, &metadata)? {
        Some(declared) if is_same_source(&declared, source) => Ok(metadata.as_mapping().cloned()),
        _ => Ok(None),
    }
}

/// Whether the file at `path` is a sidecar of `source`. Must be checked before modifying it.
pub(super) async fn belongs_to(path: &Path, source: &Path) -> Result<bool, AccessLibraryError> {
    Ok(read_metadata(path, source).await?.is_some())
}

/// Finds the sidecar of `source`.
pub(super) async fn find(source: &Path) -> Result<Option<Sidecar>, AccessLibraryError> {
    for path in candidates(source) {
        let Some(mut metadata) = read_metadata(&path, source).await? else {
            continue;
        };
        metadata.remove(LINK_FIELD);
        let text = metadata
            .remove(TEXT_FIELD)
            .ok_or_else(|| invalid(&path, format!("missing field `{TEXT_FIELD}`")))?;
        let text = serde_yaml_ng::from_value(text)
            .map_err(|e| invalid(&path, format!("`{TEXT_FIELD}`: {e}")))?;
        return Ok(Some(Sidecar {
            path,
            text,
            metadata: Value::Mapping(metadata),
        }));
    }
    Ok(None)
}

/// The sidecar name for `new_source` that is formed in the same way as `sidecar` is for `source`.
pub(super) fn corresponding_path(sidecar: &Path, source: &Path, new_source: &Path) -> PathBuf {
    if sidecar == source.with_extension(SIDECAR_EXTENSION) {
        new_source.with_extension(SIDECAR_EXTENSION)
    } else {
        new_source.with_added_extension(SIDECAR_EXTENSION)
    }
}

/// Returns the path at which a new sidecar of `source` can be created.
///
/// Fails if `source` already has a sidecar, even if `source` itself does not exist, because the
/// sidecar may hold the only copy of its text.
pub(super) async fn available_path(source: &Path) -> Result<PathBuf, AccessLibraryError> {
    if let Some(existing) = find(source).await? {
        return Err(AccessLibraryError::FileAlreadyExists(existing.path));
    }
    for path in candidates(source) {
        if !fs::try_exists(&path).await? {
            return Ok(path);
        }
    }
    Err(AccessLibraryError::SidecarNamesTaken(source.to_path_buf()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidates_prefer_the_plain_name() {
        assert_eq!(
            candidates(Path::new("dir/foo.docx")),
            [Path::new("dir/foo.md"), Path::new("dir/foo.docx.md")]
        );
        assert_eq!(candidates(Path::new("LICENSE")), [Path::new("LICENSE.md")]);
    }

    #[test]
    fn candidates_do_not_belong_to_another_source() {
        // `foo.pdf.md` would be the sidecar of `foo.pdf`
        assert_eq!(
            candidates(Path::new("foo.pdf.pdf")),
            [Path::new("foo.pdf.pdf.md")]
        );
    }

    #[test]
    fn source_follows_from_sidecar_name_and_extension() {
        // (sidecar, declared extension, source)
        for (sidecar, extension, source) in [
            ("dir/foo.md", "docx", "dir/foo.docx"),
            ("foo.docx.md", "docx", "foo.docx"),
            ("foo.pdf.md", "docx", "foo.pdf.docx"),
            ("foo.tar.md", "gz", "foo.tar.gz"),
            ("LICENSE.md", "", "LICENSE"),
        ] {
            assert_eq!(
                source_path(Path::new(sidecar), extension),
                Path::new(source)
            );
        }
    }
}
