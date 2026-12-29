//! Copies a document within its collection.

use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::Args;

use super::mv::{describe_not_updated, describe_updated, open};

/// Copy a document, along with its metadata and attachments.
#[derive(Args)]
pub struct CopyArgs {
    /// The document to copy.
    from: PathBuf,

    /// The path of the copy, or an existing folder to copy the document into.
    to: PathBuf,

    /// Update links that would no longer lead to the same file because a name is now ambiguous. This
    /// edits other documents, too.
    #[arg(long)]
    update_links: bool,
}

pub async fn run(args: CopyArgs) -> Result<()> {
    let (doc, to) = open(&args.from, &args.to).await?;
    let mut copy = doc
        .copy_to(&to)
        .await
        .with_context(|| format!("cannot copy {}", args.from.display()))?;
    let notes = if args.update_links {
        let failed = copy.update_links().await;
        describe_updated(&copy.link_changes, &failed)
    } else {
        describe_not_updated(&copy.link_changes)
    };
    eprint!("{notes}");
    println!("{}", copy.document.path().display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn links_in_other_documents_are_only_updated_on_request() {
        for update_links in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = |name: &str| dir.path().join(name);
            std::fs::create_dir(path(".markhor")).unwrap();
            std::fs::create_dir(path("folder")).unwrap();
            std::fs::write(path("folder/note.md"), "text").unwrap();
            std::fs::create_dir(path("other")).unwrap();
            std::fs::write(path("index.md"), "[[note]]").unwrap();

            run(CopyArgs {
                from: path("folder/note.md"),
                to: path("other"),
                update_links,
            })
            .await
            .unwrap();
            assert!(path("folder/note.md").is_file());
            assert!(path("other/note.md").is_file());
            let expected = match update_links {
                true => "[[folder/note]]",
                false => "[[note]]",
            };
            let text = std::fs::read_to_string(path("index.md")).unwrap();
            assert_eq!(text, expected);
        }
    }
}
