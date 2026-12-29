//! Attachments are files that belong to a document, such as the images in its text. They are stored
//! in a directory next to the document, which its metadata names.
//!
//! The directory of `foo.pdf` is `foo_files`, or `foo.pdf_files` if that name was taken. Only the
//! metadata decides whether a directory holds attachments, since people may use such names for their
//! own files.

use std::path::{Component, Path, PathBuf};

use tokio::fs;

use super::is_case_change;
use crate::library::AccessLibraryError;

const DIR_SUFFIX: &str = "_files";

/// The names a new attachments directory of `source` may have, in order of preference. There are at
/// most two.
fn candidates(source: &Path) -> Vec<String> {
    let names = [source.file_stem(), source.file_name()];
    let mut candidates: Vec<_> = names
        .into_iter()
        .flatten()
        .map(|name| {
            // Not allowed in the metadata, but some platforms allow them in file names
            let name = name.to_string_lossy().replace(['\\', ':'], "_");
            format!("{name}{DIR_SUFFIX}")
        })
        .collect();
    // Both are the same if the source has no extension
    candidates.dedup();
    candidates
}

/// The name for the attachments directory `dir` of `source` once that is at `new_source`. `None` if it
/// should stay the same, because it was not named after the document or no other name is available.
pub(super) async fn new_name(
    dir: &str,
    source: &Path,
    new_source: &Path,
) -> Result<Option<String>, AccessLibraryError> {
    if !candidates(source).iter().any(|name| name == dir) {
        return Ok(None);
    }
    let old_dir = absolute_dir(source, dir);
    for name in candidates(new_source) {
        if name == dir {
            return Ok(None);
        }
        let new_dir = new_source.with_file_name(&name);
        if !fs::try_exists(&new_dir).await? || is_case_change(&old_dir, &new_dir).await {
            return Ok(Some(name));
        }
    }
    Ok(None)
}

/// An available name for the directory of a copy of `source` at `new_source`. The name `dir` is only
/// used again if it was not named after the document, or if `prefer_old_name`.
pub(super) async fn name_for_copy(
    dir: &str,
    source: &Path,
    new_source: &Path,
    prefer_old_name: bool,
) -> Result<String, AccessLibraryError> {
    let mut names = candidates(new_source);
    if prefer_old_name || !candidates(source).iter().any(|name| name == dir) {
        names.insert(0, dir.to_string());
    }
    for name in names {
        if !fs::try_exists(absolute_dir(new_source, &name)).await? {
            return Ok(name);
        }
    }
    Err(AccessLibraryError::AttachmentNamesTaken(
        new_source.to_path_buf(),
    ))
}

/// Creates a directory for the attachments of `source`. Returns its name.
///
/// Never uses a directory that exists already, since it may be someone's own.
pub(super) async fn create_dir(source: &Path) -> Result<String, AccessLibraryError> {
    for name in candidates(source) {
        match fs::create_dir(source.with_file_name(&name)).await {
            Ok(()) => return Ok(name),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Err(AccessLibraryError::AttachmentNamesTaken(
        source.to_path_buf(),
    ))
}

/// Fails if [`create_dir`] would find no available name.
pub(super) async fn check_available(source: &Path) -> Result<(), AccessLibraryError> {
    for name in candidates(source) {
        if !fs::try_exists(source.with_file_name(name)).await? {
            return Ok(());
        }
    }
    Err(AccessLibraryError::AttachmentNamesTaken(
        source.to_path_buf(),
    ))
}

/// Whether `dir`, as stored in the metadata, is below the directory of the document. Components are
/// separated by `/` on all platforms.
pub(super) fn is_valid_dir(dir: &str) -> bool {
    !dir.is_empty() && dir.split('/').all(is_valid_name)
}

/// Whether `name` is a plain file name on all platforms, which cannot lead to another directory.
pub(super) fn is_valid_name(name: &str) -> bool {
    is_file_name(name) && !name.contains(['/', '\\', ':'])
}

/// Whether `name` is a plain file name on this platform.
pub(super) fn is_file_name(name: &str) -> bool {
    let mut components = Path::new(name).components();
    let is_normal = matches!(components.next(), Some(Component::Normal(c)) if c == name);
    // On Windows, `a:b` is a hidden part of the file `a`
    is_normal && components.next().is_none() && !(cfg!(windows) && name.contains(':'))
}

/// The absolute path of `dir`, which must be valid, for the document at `source`.
pub(super) fn absolute_dir(source: &Path, dir: &str) -> PathBuf {
    let mut path = source.to_path_buf();
    path.pop();
    path.extend(dir.split('/'));
    path
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directories_outside_of_the_documents_own_are_invalid() {
        for dir in ["foo_files", "attachments/foo", "my files", ".hidden"] {
            assert!(is_valid_dir(dir), "{dir}");
        }
        for dir in [
            "",
            ".",
            "..",
            "/",
            "/foo",
            "foo/",
            "./foo",
            "../foo",
            "foo/../..",
            "a//b",
            "a\\b",
            "C:",
            "C:foo",
            "C:/foo",
        ] {
            assert!(!is_valid_dir(dir), "{dir}");
        }
    }

    #[test]
    fn directory_names_are_valid_for_all_documents() {
        for name in ["Notes: 2024.pdf", "Notes\\2024.pdf", "Notes: 2024"] {
            // Backslashes separate folders on Windows
            for dir in candidates(Path::new(name)) {
                assert!(is_valid_dir(&dir), "{dir}");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn document_names_can_contain_what_the_platform_allows() {
        assert!(is_file_name("a: b.pdf"));
        assert!(is_file_name("a\\b.pdf"));
    }
}
