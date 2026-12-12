use std::collections::HashMap;

use crate::extension::CompFingerprint;

pub struct Cache {
    chunks: HashMap<CompFingerprint, ChunkCache>,
}

pub struct ChunkCache {
    parts: HashMap<String, Vec<()>>,
}
