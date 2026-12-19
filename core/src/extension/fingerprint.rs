use std::{
    fmt,
    hash::{Hash, Hasher},
    marker::PhantomData,
    sync::Arc,
};

use sha2::{Digest, Sha256};
use thiserror::Error;

use super::{Comp, ComponentType, Extension};
use crate::{chat::ChatModel, chunking::Chunker, embedding::EmbeddingModel};

const MAX_DISCRIMINANT_ALIAS_LEN: usize = 32;
const HASH_HEX_LEN: usize = 16;

/// Identity shared by all typed fingerprints.
///
/// The extension URI, extension name, and discriminant are stored concatenated in one
/// boxed string, with offsets marking the boundaries. Equality and hashing use the URI
/// and discriminant only.
#[derive(Debug, Clone)]
struct Identity {
    text: Box<str>,
    uri_end: usize,
    name_end: usize,
}

impl Identity {
    fn new(extension: &Arc<dyn Extension>, discriminant: &str) -> Self {
        let (uri, name) = (extension.uri(), extension.name());
        Self {
            text: [uri, name, discriminant].concat().into(),
            uri_end: uri.len(),
            name_end: uri.len() + name.len(),
        }
    }

    fn extension_uri(&self) -> &str {
        &self.text[..self.uri_end]
    }

    fn extension_name(&self) -> &str {
        &self.text[self.uri_end..self.name_end]
    }

    fn discriminant(&self) -> &str {
        &self.text[self.name_end..]
    }

    fn hash_hex(&self, component_type: &str) -> String {
        let mut hasher = Sha256::new();
        for field in [
            self.extension_uri().as_bytes(),
            component_type.as_bytes(),
            self.discriminant().as_bytes(),
        ] {
            hasher.update((field.len() as u64).to_le_bytes());
            hasher.update(field);
        }
        hasher.finalize()[..HASH_HEX_LEN / 2]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }
}

impl PartialEq for Identity {
    fn eq(&self, other: &Self) -> bool {
        self.extension_uri() == other.extension_uri() && self.discriminant() == other.discriminant()
    }
}

impl Eq for Identity {}

impl Hash for Identity {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.extension_uri().hash(state);
        self.discriminant().hash(state);
    }
}

/// Placeholder type argument of the umbrella `Fingerprint`, which covers every component kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AnyComponent;

/// Component kinds that `Fingerprint` can be specialised to.
pub trait FingerprintKind: 'static {
    const COMPONENT_TYPE: ComponentType;
    fn discriminant(comp: &Comp<Self>) -> String;
}

impl FingerprintKind for dyn Chunker {
    const COMPONENT_TYPE: ComponentType = ComponentType::Chunker;

    fn discriminant(comp: &Comp<Self>) -> String {
        comp.config_id()
    }
}

impl FingerprintKind for dyn ChatModel {
    const COMPONENT_TYPE: ComponentType = ComponentType::ChatModel;

    fn discriminant(comp: &Comp<Self>) -> String {
        comp.model_name().to_string()
    }
}

impl FingerprintKind for dyn EmbeddingModel {
    const COMPONENT_TYPE: ComponentType = ComponentType::EmbeddingModel;

    fn discriminant(comp: &Comp<Self>) -> String {
        comp.model_name().to_string()
    }
}

/// Fingerprint of a component of kind `C`.
///
/// `C` guarantees the component kind at compile time. The default `AnyComponent` is the
/// umbrella type for heterogeneous collections.
pub struct Fingerprint<C: ?Sized = AnyComponent> {
    identity: Identity,
    component_type: ComponentType,
    kind: PhantomData<fn() -> C>,
}

impl<C: ?Sized> Clone for Fingerprint<C> {
    fn clone(&self) -> Self {
        Self {
            identity: self.identity.clone(),
            component_type: self.component_type,
            kind: PhantomData,
        }
    }
}

impl<C: ?Sized> fmt::Debug for Fingerprint<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Fingerprint")
            .field("identity", &self.identity)
            .field("component_type", &self.component_type)
            .finish()
    }
}

impl<C: ?Sized> PartialEq for Fingerprint<C> {
    fn eq(&self, other: &Self) -> bool {
        self.identity == other.identity && self.component_type == other.component_type
    }
}

impl<C: ?Sized> Eq for Fingerprint<C> {}

impl<C: ?Sized> Hash for Fingerprint<C> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.identity.hash(state);
        self.component_type.hash(state);
    }
}

impl<C: FingerprintKind + ?Sized> From<&Comp<C>> for Fingerprint<C> {
    fn from(comp: &Comp<C>) -> Self {
        Self {
            identity: Identity::new(comp.extension(), &C::discriminant(comp)),
            component_type: C::COMPONENT_TYPE,
            kind: PhantomData,
        }
    }
}

impl<C: FingerprintKind + ?Sized> From<Fingerprint<C>> for Fingerprint {
    fn from(fingerprint: Fingerprint<C>) -> Self {
        Self {
            identity: fingerprint.identity,
            component_type: fingerprint.component_type,
            kind: PhantomData,
        }
    }
}

impl<C: FingerprintKind + ?Sized> From<&Comp<C>> for Fingerprint {
    fn from(comp: &Comp<C>) -> Self {
        Fingerprint::<C>::from(comp).into()
    }
}

impl<C: FingerprintKind + ?Sized> TryFrom<Fingerprint> for Fingerprint<C> {
    type Error = WrongFingerprintType;

    fn try_from(fingerprint: Fingerprint) -> Result<Self, Self::Error> {
        if fingerprint.component_type == C::COMPONENT_TYPE {
            Ok(Self {
                identity: fingerprint.identity,
                component_type: fingerprint.component_type,
                kind: PhantomData,
            })
        } else {
            Err(WrongFingerprintType {
                expected: C::COMPONENT_TYPE,
                found: fingerprint.component_type,
            })
        }
    }
}

impl<C: ?Sized> Fingerprint<C> {
    pub fn component_type(&self) -> ComponentType {
        self.component_type
    }

    /// Readable, filesystem-safe alias that is unique in practice.
    ///
    /// Format: `{extension name}-{component type}-{discriminant}-{hash}`, where the
    /// discriminant is truncated and the hash is derived from the full URI, type, and
    /// discriminant. Empty parts are omitted.
    pub fn full_alias(&self) -> String {
        let component_type = self.component_type.to_string();
        let readable = join_parts([
            slug(self.identity.extension_name()),
            component_type.clone(),
            truncate_slug(self.identity.discriminant(), MAX_DISCRIMINANT_ALIAS_LEN),
        ]);
        format!("{readable}-{}", self.identity.hash_hex(&component_type))
    }

    /// Readable, filesystem-safe alias without a type tag or hash.
    ///
    /// Format: `{extension name}-{discriminant}`, or just the extension name if the
    /// discriminant is empty. Distinct fingerprints can share a short alias, so callers
    /// must check for collisions if they use it as a key.
    pub fn short_alias(&self) -> String {
        let alias = join_parts([
            slug(self.identity.extension_name()),
            slug(self.identity.discriminant()),
        ]);
        if alias.is_empty() {
            self.component_type.to_string()
        } else {
            alias
        }
    }
}

#[derive(Debug, Error)]
#[error("expected a {expected} fingerprint, found a {found} fingerprint")]
pub struct WrongFingerprintType {
    pub expected: ComponentType,
    pub found: ComponentType,
}

/// Lowercase ASCII alphanumerics; every other run of characters becomes a single `-`.
fn slug(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

fn truncate_slug(s: &str, max_len: usize) -> String {
    let mut out = slug(s);
    out.truncate(max_len);
    while out.ends_with('-') {
        out.pop();
    }
    out
}

fn join_parts(parts: impl IntoIterator<Item = String>) -> String {
    parts
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        chunking::ChunkerError, embedding::test_utils::MockEmbedderExtension,
        extension::TryIntoComp,
    };
    use async_trait::async_trait;
    use std::ops::Range;

    struct ConfigChunker(String);

    impl Chunker for ConfigChunker {
        fn chunk(&self, _source_text: &str) -> Result<Vec<Range<usize>>, ChunkerError> {
            Ok(vec![])
        }

        fn config_id(&self) -> String {
            self.0.clone()
        }
    }

    #[derive(Clone)]
    struct ConfigExtension {
        uri: &'static str,
        config: String,
    }

    #[async_trait]
    impl Extension for ConfigExtension {
        fn uri(&self) -> &str {
            self.uri
        }

        fn name(&self) -> &str {
            "Config Chunker"
        }

        fn description(&self) -> &str {
            "Chunker with a configurable config id"
        }

        fn chunkers(&self) -> Vec<Box<dyn Chunker>> {
            vec![Box::new(ConfigChunker(self.config.clone()))]
        }
    }

    fn config_chunker(uri: &'static str, config: &str) -> Comp<dyn Chunker> {
        TryIntoComp(ConfigExtension {
            uri,
            config: config.to_string(),
        })
        .try_into()
        .unwrap()
    }

    fn chunker_fingerprint(uri: &'static str, config: &str) -> Fingerprint {
        let typed = Fingerprint::<dyn Chunker>::from(&config_chunker(uri, config));
        typed.into()
    }

    #[test]
    fn configs_of_one_extension_get_different_aliases() {
        let a = chunker_fingerprint("markhor://test/chunker", "5");
        let b = chunker_fingerprint("markhor://test/chunker", "10");

        assert_ne!(a, b);
        assert_ne!(a.full_alias(), b.full_alias());
        assert_ne!(a.short_alias(), b.short_alias());
    }

    #[test]
    fn same_name_different_uri_shares_short_alias_but_not_full() {
        let a = chunker_fingerprint("markhor://test/a", "5");
        let b = chunker_fingerprint("markhor://test/b", "5");

        assert_eq!(a.short_alias(), b.short_alias());
        assert_ne!(a.full_alias(), b.full_alias());
    }

    #[test]
    fn short_alias_is_name_and_discriminant() {
        let with_config = chunker_fingerprint("markhor://test/chunker", "10");
        let without_config = chunker_fingerprint("markhor://test/chunker", "");

        assert_eq!(with_config.short_alias(), "config-chunker-10");
        assert_eq!(without_config.short_alias(), "config-chunker");
    }

    #[test]
    fn full_alias_is_filesystem_safe_and_bounded() {
        let config = format!("Some/Odd Config: v1.2 {}", "x".repeat(300));
        let fingerprint = chunker_fingerprint("markhor://test/chunker", &config);
        let alias = fingerprint.full_alias();

        assert!(
            alias
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
            "unexpected characters in {alias}"
        );
        assert!(alias.len() < 100, "alias too long: {alias}");
        assert!(alias.starts_with("config-chunker-chunker-some-odd-config-v1-2-"));
    }

    #[test]
    fn embedding_fingerprint_uses_model_name_as_discriminant() {
        let embedder: Comp<dyn EmbeddingModel> = TryIntoComp(MockEmbedderExtension::new(vec!["a"]))
            .try_into()
            .unwrap();
        let typed = Fingerprint::<dyn EmbeddingModel>::from(&embedder);
        let fingerprint: Fingerprint = typed.into();

        assert_eq!(fingerprint.component_type(), ComponentType::EmbeddingModel);
        assert_eq!(fingerprint.short_alias(), "mock-embedder-mock");
    }

    #[test]
    fn downcast_round_trips_and_rejects_wrong_type() {
        let chunker = config_chunker("markhor://test/chunker", "5");
        let typed = Fingerprint::<dyn Chunker>::from(&chunker);
        let umbrella: Fingerprint = typed.clone().into();

        assert_eq!(
            Fingerprint::<dyn Chunker>::try_from(umbrella.clone()).unwrap(),
            typed
        );

        let err = Fingerprint::<dyn ChatModel>::try_from(umbrella).unwrap_err();
        assert_eq!(err.expected, ComponentType::ChatModel);
        assert_eq!(err.found, ComponentType::Chunker);
    }

    #[test]
    fn different_kinds_with_same_uri_and_discriminant_are_distinct() {
        let chunker = chunker_fingerprint("markhor://embedder/mock", "mock");
        let embedder_comp: Comp<dyn EmbeddingModel> =
            TryIntoComp(MockEmbedderExtension::new(vec!["a"]))
                .try_into()
                .unwrap();
        let embedder = Fingerprint::from(&embedder_comp);

        assert_ne!(chunker, embedder);
    }
}
