//! How replies read into the types their requests declare.

use std::ops::Deref;

use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::Value;

/// A type a reply's body reads into: JSON, unless it is an [`Xml`].
pub trait Decode: Sized {
    fn decode(body: &[u8]) -> Result<Self, String>;
}

impl<T: DeserializeOwned> Decode for T {
    fn decode(body: &[u8]) -> Result<Self, String> {
        serde_json::from_slice(body).map_err(|e| e.to_string())
    }
}

/// A field that is `None` when it is absent or of another shape, never an error.
#[derive(Deserialize)]
#[serde(from = "Value", bound = "T: DeserializeOwned")]
pub(crate) struct Lenient<T>(pub Option<T>);

/// A list that leaves out each element of another shape.
pub(crate) type Each<T> = Lenient<Vec<Lenient<T>>>;

impl<T: DeserializeOwned> From<Value> for Lenient<T> {
    fn from(v: Value) -> Self {
        Self(T::deserialize(v).ok())
    }
}

impl<T> Default for Lenient<T> {
    fn default() -> Self {
        Self(None)
    }
}

impl<T> Deref for Lenient<T> {
    type Target = Option<T>;
    fn deref(&self) -> &Option<T> {
        &self.0
    }
}

impl<T> Each<T> {
    pub(crate) fn each(&self) -> impl Iterator<Item = &T> {
        self.iter().flatten().filter_map(|e| e.as_ref())
    }

    /// The first element, if it is of the shape.
    pub(crate) fn first(&self) -> Option<&T> {
        self.as_ref()?.first()?.as_ref()
    }
}
