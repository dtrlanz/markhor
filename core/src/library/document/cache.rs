use std::collections::HashMap;

pub struct Cache {
    chunks: HashMap<String, ChunkCache>,
}

pub struct ChunkCache {
    parts: HashMap<String, Vec<()>>,
}
