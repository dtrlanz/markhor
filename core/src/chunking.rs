use std::ops::Range;
use thiserror::Error;

/// Trait for algorithms that split source text into logical chunks.
///
/// Implementations of this trait define specific strategies for determining
/// chunk boundaries (e.g., based on Markdown structure, fixed size, sentences).
///
/// The trait returns byte ranges within the original text rather than the
/// chunk text itself.
pub trait Chunker: Send + Sync {
    /// Chunks the provided source text according to the implementation's strategy.
    ///
    /// # Arguments
    ///
    /// * `source_text`: The source text document to be chunked.
    ///
    /// # Returns
    ///
    /// A `Result` containing either:
    /// * `Ok(Vec<Range<usize>>)`: The byte ranges (`start..end`) of the identified
    ///   chunks within `source_text`.
    /// * `Err(ChunkerError)`: An error that occurred during chunking.
    fn chunk(&self, source_text: &str) -> Result<Vec<Range<usize>>, ChunkerError>;

    /// Uniquely identifies the chunker's configuration.
    ///
    /// For any possible configuration affecting the chunker's output, this
    /// method should return a unique string. The string need not be
    /// parsable or human-readable. For example:
    /// - A chunker with a single option for chunk length might simply return
    ///   that number.
    /// - A highly configurable chunker whose constructor takes a complex
    ///   `Options` struct might return a hash of that struct.
    /// - A chunker without any configurable options may return an empty
    ///   string.
    fn config_key(&self) -> String;
}

/// Errors that can occur during the chunking process.
#[derive(Debug, Error)]
pub enum ChunkerError {
    /// A general error occurred during chunk processing logic.
    #[error("Chunker processing failed: {0}")]
    Processing(String),

    /// The configuration provided or inherent to the chunker is invalid.
    #[error("Invalid chunker configuration: {0}")]
    Configuration(String),
    // Add other generic error types applicable across different chunkers if identified
}

#[cfg(test)]
pub(crate) mod test_chunker {
    use super::*;

    /// A simple test chunker that chunks text into fixed-size byte ranges, ignoring semantic structure.
    #[derive(Debug, Clone)]
    pub struct FixedSizeChunker {
        chunk_size: usize,
    }

    impl FixedSizeChunker {
        pub fn new(chunk_size: usize) -> Self {
            Self { chunk_size }
        }
    }

    #[async_trait::async_trait]
    impl Chunker for FixedSizeChunker {
        fn chunk(&self, source_text: &str) -> Result<Vec<Range<usize>>, ChunkerError> {
            if self.chunk_size == 0 {
                return Err(ChunkerError::Configuration(
                    "chunk_size must be greater than 0".to_string(),
                ));
            }

            let mut chunks = Vec::new();
            let mut start = 0;
            let text_len = source_text.len();

            while start < text_len {
                let end = usize::min(start + self.chunk_size, text_len);
                chunks.push(start..end);
                start = end;
            }

            Ok(chunks)
        }

        fn config_key(&self) -> String {
            format!("{}", self.chunk_size)
        }
    }

    #[derive(Debug, Clone)]
    pub struct FixedSizeChunkerExtension {
        chunk_size: usize,
    }

    impl FixedSizeChunkerExtension {
        pub fn new(chunk_size: usize) -> Self {
            Self { chunk_size }
        }
    }

    impl crate::extension::Extension for FixedSizeChunkerExtension {
        fn uri(&self) -> &str {
            "markhor://chunker/fixed-size"
        }

        fn name(&self) -> &str {
            "Fixed Size Chunker"
        }

        fn description(&self) -> &str {
            "A simple chunker that splits text into fixed-size byte ranges, ignoring semantic structure."
        }

        fn chunkers(&self) -> Vec<Box<dyn Chunker>> {
            vec![Box::new(FixedSizeChunker::new(self.chunk_size))]
        }
    }
}
