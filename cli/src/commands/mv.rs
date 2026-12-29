//! Moves or renames a document within its collection.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::Args;
use markhor_core::library::{AccessLibraryError, Document, Folder};

/// Move or rename a document, along with its metadata and attachments.
#[derive(Args)]
pub struct MoveArgs {
    /// The document to move.
    from: PathBuf,

    /// The new path, or an existing folder to move the document into.
    to: PathBuf,
}

pub async fn run(args: MoveArgs) -> Result<()> {
    let from = std::path::absolute(&args.from)?;
    let to = std::path::absolute(&args.to)?;
    let (Some(folder), Some(name)) = (from.parent(), from.file_name()) else {
        bail!("{} is not a document", from.display());
    };
    let to = if to.is_dir() { to.join(name) } else { to };

    let mut doc = Folder::open(folder)
        .await
        .with_context(|| format!("cannot open the folder of {}", from.display()))?
        .document(name)
        .await
        .with_context(|| format!("cannot open {}", from.display()))?;
    let broken = move_doc(&mut doc, &to)
        .await
        .with_context(|| format!("cannot move {}", from.display()))?;
    eprint!("{}", describe(&broken));
    println!("{}", doc.path().display());
    Ok(())
}

/// Links that worked before a document was moved, but no longer do.
#[derive(Debug, Default)]
struct BrokenLinks {
    /// Other documents that link to the old location.
    incoming: Vec<PathBuf>,
    /// Targets of links in the moved document.
    outgoing: Vec<String>,
    /// Documents that could not be searched.
    unreadable: Vec<PathBuf>,
}

async fn move_doc(doc: &mut Document, to: &Path) -> Result<BrokenLinks, AccessLibraryError> {
    let backlinks = doc.backlinks().await?;
    let broken_before = doc.broken_links().await?;
    doc.move_to(to).await?;

    let mut incoming = Vec::new();
    for backlink in backlinks.links {
        if !doc.is_target_of(&backlink).await? {
            incoming.push(backlink.source);
        }
    }
    incoming.dedup();
    let mut outgoing = Vec::new();
    for link in doc.broken_links().await? {
        if !broken_before.contains(&link) && !outgoing.contains(&link.target) {
            outgoing.push(link.target);
        }
    }
    Ok(BrokenLinks {
        incoming,
        outgoing,
        unreadable: backlinks.unreadable,
    })
}

/// Describes what the user may want to fix. Empty if there is nothing.
fn describe(broken: &BrokenLinks) -> String {
    let mut output = String::new();
    let mut list = |heading: &str, items: Vec<String>| {
        if !items.is_empty() {
            output.push_str(&format!("note: {heading}\n"));
            for item in items {
                output.push_str(&format!("  {item}\n"));
            }
        }
    };
    let display = |paths: &[PathBuf]| paths.iter().map(|p| p.display().to_string()).collect();
    list(
        "these documents still link to the old location:",
        display(&broken.incoming),
    );
    list(
        "these links in the moved document no longer work:",
        broken.outgoing.clone(),
    );
    list(
        "these documents could not be searched for links:",
        display(&broken.unreadable),
    );
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn run_move(from: PathBuf, to: PathBuf) -> Result<()> {
        run(MoveArgs { from, to }).await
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
    async fn reports_only_links_broken_by_the_move() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("folder")).unwrap();
        for (name, text) in [
            ("a.md", "[x](b.md) [y](b.md) [z](missing.md) [r](/b.md)"),
            ("b.md", "[x](a.md) [y](a.md)"),
            ("c.md", "[[a]]"),
        ] {
            std::fs::write(dir.path().join(name), text).unwrap();
        }
        let folder = Folder::open(dir.path()).await.unwrap();
        let mut doc = folder.document("a.md").await.unwrap();

        let broken = move_doc(&mut doc, Path::new("folder/a.md")).await.unwrap();
        assert_eq!(broken.incoming, [Path::new("b.md")]);
        assert_eq!(broken.outgoing, ["b.md"]);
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
