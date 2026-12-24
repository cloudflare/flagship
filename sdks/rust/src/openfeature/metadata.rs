//! Client, provider, and flag metadata types for OpenFeature v0.9.0.

use std::collections::BTreeMap;
use std::sync::Arc;

/// Immutable metadata identifying an OpenFeature client.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ClientMetadata {
    domain: Option<Arc<str>>,
    version: Option<Arc<str>>,
}

impl ClientMetadata {
    /// Creates client metadata with an optional `domain`.
    #[must_use]
    pub fn new(domain: Option<Arc<str>>) -> Self {
        Self {
            domain,
            version: None,
        }
    }

    /// Creates client metadata with an optional `domain` and optional `version`.
    #[must_use]
    pub fn with_version(domain: Option<Arc<str>>, version: Option<Arc<str>>) -> Self {
        Self { domain, version }
    }

    /// Returns the client's domain name, if configured.
    #[must_use]
    pub fn domain(&self) -> Option<&str> {
        self.domain.as_deref()
    }

    /// Returns the shared [`Arc<str>`] domain handle, if configured.
    #[must_use]
    pub const fn domain_arc(&self) -> Option<&Arc<str>> {
        self.domain.as_ref()
    }

    /// Returns the client's version string, if configured.
    #[must_use]
    pub fn version(&self) -> Option<&str> {
        self.version.as_deref()
    }
}

/// Immutable metadata identifying an OpenFeature provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderMetadata {
    name: Arc<str>,
}

impl ProviderMetadata {
    /// Creates new [`ProviderMetadata`] with the given provider `name`.
    #[must_use]
    pub fn new(name: impl Into<Arc<str>>) -> Self {
        Self { name: name.into() }
    }

    /// Returns the provider's name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the shared [`Arc<str>`] provider name.
    #[must_use]
    pub const fn name_arc(&self) -> &Arc<str> {
        &self.name
    }
}

/// Scalar value permitted inside [`FlagMetadata`] per OpenFeature v0.9.0.
#[derive(Debug, Clone, PartialEq)]
pub enum FlagMetadataValue {
    /// Boolean metadata value.
    Bool(bool),
    /// Signed 64-bit integer metadata value.
    Int(i64),
    /// 64-bit floating-point metadata value.
    Float(f64),
    /// UTF-8 string metadata value.
    String(String),
}

impl FlagMetadataValue {
    /// Returns the boolean value if this is [`FlagMetadataValue::Bool`].
    #[must_use]
    pub const fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(v) => Some(*v),
            _ => None,
        }
    }

    /// Returns the `i64` value if this is [`FlagMetadataValue::Int`].
    #[must_use]
    pub const fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Int(v) => Some(*v),
            _ => None,
        }
    }

    /// Returns the `f64` value if this is [`FlagMetadataValue::Float`].
    #[must_use]
    pub const fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Float(v) => Some(*v),
            _ => None,
        }
    }

    /// Returns the string slice if this is [`FlagMetadataValue::String`].
    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(v) => Some(v.as_str()),
            _ => None,
        }
    }
}

impl From<bool> for FlagMetadataValue {
    fn from(value: bool) -> Self {
        Self::Bool(value)
    }
}

impl From<i32> for FlagMetadataValue {
    fn from(value: i32) -> Self {
        Self::Int(i64::from(value))
    }
}

impl From<i64> for FlagMetadataValue {
    fn from(value: i64) -> Self {
        Self::Int(value)
    }
}

impl From<f64> for FlagMetadataValue {
    fn from(value: f64) -> Self {
        Self::Float(value)
    }
}

impl From<String> for FlagMetadataValue {
    fn from(value: String) -> Self {
        Self::String(value)
    }
}

impl From<&str> for FlagMetadataValue {
    fn from(value: &str) -> Self {
        Self::String(value.to_owned())
    }
}

/// Immutable, cheaply cloneable flag metadata returned with flag resolutions.
///
/// [`FlagMetadata::empty`] performs zero heap allocations and cloning a populated
/// `FlagMetadata` only increments an [`Arc`] reference count.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct FlagMetadata {
    entries: Option<Arc<BTreeMap<String, FlagMetadataValue>>>,
}

impl FlagMetadata {
    /// Returns an empty [`FlagMetadata`] with zero heap allocations.
    #[must_use]
    pub const fn empty() -> Self {
        Self { entries: None }
    }

    /// Creates [`FlagMetadata`] from an owned map.
    ///
    /// If `entries` is empty, returns [`FlagMetadata::empty`] without allocating an [`Arc`].
    #[must_use]
    pub fn from_map(entries: BTreeMap<String, FlagMetadataValue>) -> Self {
        if entries.is_empty() {
            Self::empty()
        } else {
            Self {
                entries: Some(Arc::new(entries)),
            }
        }
    }

    /// Returns a new [`FlagMetadata`] with `key` set to `value`.
    #[must_use]
    pub fn with(self, key: impl Into<String>, value: impl Into<FlagMetadataValue>) -> Self {
        let mut map = match self.entries {
            Some(arc) => (*arc).clone(),
            None => BTreeMap::new(),
        };
        map.insert(key.into(), value.into());
        Self::from_map(map)
    }

    /// Returns `true` if no metadata entries are present.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.as_ref().is_none_or(|m| m.is_empty())
    }

    /// Returns the number of metadata entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.as_ref().map_or(0, |m| m.len())
    }

    /// Looks up a raw [`FlagMetadataValue`] by `key`.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&FlagMetadataValue> {
        self.entries.as_ref().and_then(|m| m.get(key))
    }

    /// Returns a boolean metadata value for `key`, if present and of type `Bool`.
    #[must_use]
    pub fn get_bool(&self, key: &str) -> Option<bool> {
        self.get(key).and_then(FlagMetadataValue::as_bool)
    }

    /// Returns an integer metadata value for `key`, if present and of type `Int`.
    #[must_use]
    pub fn get_i64(&self, key: &str) -> Option<i64> {
        self.get(key).and_then(FlagMetadataValue::as_i64)
    }

    /// Returns a floating-point metadata value for `key`, if present and of type `Float`.
    #[must_use]
    pub fn get_f64(&self, key: &str) -> Option<f64> {
        self.get(key).and_then(FlagMetadataValue::as_f64)
    }

    /// Returns a string metadata value for `key`, if present and of type `String`.
    #[must_use]
    pub fn get_str(&self, key: &str) -> Option<&str> {
        self.get(key).and_then(FlagMetadataValue::as_str)
    }

    /// Iterates over all `(key, value)` metadata pairs in key-sorted order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &FlagMetadataValue)> {
        self.entries
            .iter()
            .flat_map(|m| m.iter().map(|(k, v)| (k.as_str(), v)))
    }
}

impl From<BTreeMap<String, FlagMetadataValue>> for FlagMetadata {
    fn from(entries: BTreeMap<String, FlagMetadataValue>) -> Self {
        Self::from_map(entries)
    }
}
