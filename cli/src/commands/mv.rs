//! Moves or renames a document within its collection.

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::Args;
use markhor_core::{
    library::{AccessLibraryError, Backlinks, Document, Folder},
    markdown::Link,
};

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
    let links = WorkingLinks::find(&doc)
        .await
        .with_context(|| format!("cannot search for links to {}", from.display()))?;
    doc.move_to(&to)
        .await
        .with_context(|| format!("cannot move {}", from.display()))?;
    // The document has been moved, so failing now would be misleading
    match links.broken_by_move(&doc).await {
        Ok(broken) => eprint!("{}", describe(&broken)),
        Err(e) => eprintln!("note: could not check which links still work: {e}"),
    }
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

/// The state of links before a document is moved.
struct WorkingLinks {
    backlinks: Backlinks,
    already_broken: Vec<Link>,
}

impl WorkingLinks {
    async fn find(doc: &Document) -> Result<Self, AccessLibraryError> {
        Ok(Self {
            backlinks: doc.backlinks().await?,
            already_broken: doc.broken_links().await?,
        })
    }

    /// `doc` is the same document after the move.
    async fn broken_by_move(self, doc: &Document) -> Result<BrokenLinks, AccessLibraryError> {
        let mut incoming = Vec::new();
        for backlink in self.backlinks.links {
            if !doc.is_target_of(&backlink).await? {
                incoming.push(backlink.source);
            }
        }
        incoming.dedup();
        let mut outgoing = Vec::new();
        for link in doc.broken_links().await? {
            if !self.already_broken.contains(&link) && !outgoing.contains(&link.target) {
                outgoing.push(link.target);
            }
        }
        Ok(BrokenLinks {
            incoming,
            outgoing,
            unreadable: self.backlinks.unreadable,
        })
    }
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
    use std::path::Path;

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

        let links = WorkingLinks::find(&doc).await.unwrap();
        doc.move_to("folder/a.md").await.unwrap();
        let broken = links.broken_by_move(&doc).await.unwrap();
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
