//! Moves or renames a document within its collection.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::Args;
use markhor_core::library::{
    AccessLibraryError, Document, Folder, LinkChanges, LinkUpdate, ManualLinkReason,
};

/// Move or rename a document, along with its metadata and attachments.
#[derive(Args)]
pub struct MoveArgs {
    /// The document to move.
    from: PathBuf,

    /// The new path, or an existing folder to move the document into.
    to: PathBuf,

    /// Update links that would no longer lead to the same file. This edits other documents, too.
    #[arg(long)]
    update_links: bool,
}

pub async fn run(args: MoveArgs) -> Result<()> {
    let (mut doc, to) = open(&args.from, &args.to).await?;
    let cannot_move = || format!("cannot move {}", args.from.display());
    let notes = if args.update_links {
        let (changes, failed) = doc
            .move_and_update_links(&to)
            .await
            .with_context(cannot_move)?;
        describe_updated(&changes, &failed)
    } else {
        let changes = doc.link_changes(&to).await.with_context(cannot_move)?;
        doc.move_to(&to).await.with_context(cannot_move)?;
        describe_not_updated(&changes)
    };
    eprint!("{notes}");
    println!("{}", doc.path().display());
    Ok(())
}

/// Opens the document at `from`. Also returns the absolute path to move or copy it to, given that `to`
/// can be an existing folder.
pub(super) async fn open(from: &Path, to: &Path) -> Result<(Document, PathBuf)> {
    let from = std::path::absolute(from)?;
    let to = std::path::absolute(to)?;
    let (Some(folder), Some(name)) = (from.parent(), from.file_name()) else {
        bail!("{} is not a document", from.display());
    };
    let to = if to.is_dir() { to.join(name) } else { to };

    let doc = Folder::open(folder)
        .await
        .with_context(|| format!("cannot open the folder of {}", from.display()))?
        .document(name)
        .await
        .with_context(|| format!("cannot open {}", from.display()))?;
    Ok((doc, to))
}

/// Describes what the user may want to fix. Empty if there is nothing.
pub(super) fn describe_not_updated(changes: &LinkChanges) -> String {
    let updates = changes.updates.iter().map(describe_update);
    list(
        "these links no longer lead to the same file (--update-links would have updated them):",
        updates,
    ) + &describe_remaining(changes)
}

/// Describes what has been changed and what is left to do.
pub(super) fn describe_updated(
    changes: &LinkChanges,
    failed: &[(PathBuf, AccessLibraryError)],
) -> String {
    let has_failed = |source: &PathBuf| failed.iter().any(|(path, _)| path == source);
    let (failed_updates, updates): (Vec<_>, Vec<_>) =
        changes.updates.iter().partition(|u| has_failed(&u.source));
    let errors = failed.iter();
    list("updated links:", updates.into_iter().map(describe_update))
        + &list(
            "these documents could not be changed:",
            errors.map(|(path, e)| format!("{}: {e}", path.display())),
        )
        + &list(
            "so these links still have to be updated:",
            failed_updates.into_iter().map(describe_update),
        )
        + &describe_remaining(changes)
}

fn describe_remaining(changes: &LinkChanges) -> String {
    let manual = changes.manual.iter().map(|link| {
        let reason = match link.reason {
            ManualLinkReason::Ambiguous => "several files have this name",
            ManualLinkReason::InMetadata => "in the metadata",
            ManualLinkReason::Unsupported => "cannot be updated automatically",
        };
        format!("{}: {} ({reason})", link.source.display(), link.target)
    });
    let unreadable = changes.unreadable.iter();
    list("check these links by hand:", manual)
        + &list(
            "these documents could not be searched for links:",
            unreadable.map(|path| path.display().to_string()),
        )
}

fn describe_update(update: &LinkUpdate) -> String {
    let LinkUpdate {
        source,
        old_target,
        new_target,
    } = update;
    format!("{}: {old_target} -> {new_target}", source.display())
}

/// Empty if there are no items.
fn list(heading: &str, items: impl Iterator<Item = String>) -> String {
    let items: String = items.map(|item| format!("  {item}\n")).collect();
    match items.is_empty() {
        true => items,
        false => format!("note: {heading}\n{items}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn run_move(from: PathBuf, to: PathBuf) -> Result<()> {
        run(MoveArgs {
            from,
            to,
            update_links: false,
        })
        .await
    }

    #[tokio::test]
    async fn target_is_a_new_path_or_an_existing_folder() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        std::fs::create_dir(path(".markhor")).unwrap();
        std::fs::create_dir(path("folder")).unwrap();
        std::fs::write(path("a.md"), "text").unwrap();

        run_move(path("a.md"), path("b.md")).await.unwrap();
        assert!(path("b.md").is_file());

        run_move(path("b.md"), path("folder")).await.unwrap();
        assert!(path("folder/b.md").is_file());

        // The other folder is in the same collection
        run_move(path("folder/b.md"), path("c.md")).await.unwrap();
        assert!(path("c.md").is_file());
    }

    #[tokio::test]
    async fn links_are_only_updated_on_request() {
        for update_links in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = |name: &str| dir.path().join(name);
            std::fs::write(path("note.md"), "text").unwrap();
            std::fs::write(path("index.md"), "[x](note.md)").unwrap();

            run(MoveArgs {
                from: path("note.md"),
                to: path("new.md"),
                update_links,
            })
            .await
            .unwrap();
            let expected = match update_links {
                true => "[x](new.md)",
                false => "[x](note.md)",
            };
            let text = std::fs::read_to_string(path("index.md")).unwrap();
            assert_eq!(text, expected);
        }
    }

    #[test]
    fn failed_updates_are_not_reported_as_done() {
        let update = |source: &str| LinkUpdate {
            source: source.into(),
            old_target: "old.md".to_string(),
            new_target: "new.md".to_string(),
        };
        let mut changes = LinkChanges::default();
        changes.updates = vec![update("a.md"), update("b.md")];
        let error = AccessLibraryError::TextConflict("a.md".into());
        let notes = describe_updated(&changes, &[("a.md".into(), error)]);
        assert_eq!(
            notes,
            "note: updated links:\n  b.md: old.md -> new.md\n\
            note: these documents could not be changed:\n  \
              a.md: Text in a.md was changed by someone else since the document was loaded\n\
            note: so these links still have to be updated:\n  a.md: old.md -> new.md\n"
        );
    }

    #[tokio::test]
    async fn target_folder_must_exist_and_be_in_the_collection() {
        let dir = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let note = dir.path().join("a.md");
        std::fs::write(&note, "text").unwrap();

        for to in [
            dir.path().join("missing").join("a.md"),
            elsewhere.path().to_path_buf(),
        ] {
            run_move(note.clone(), to).await.unwrap_err();
            assert!(note.is_file());
        }
    }
}
