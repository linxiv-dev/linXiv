//! How replies read into the types their requests declare.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::ops::Deref;

use quick_xml::escape::{resolve_predefined_entity, unescape};
use quick_xml::events::{BytesRef, BytesStart, Event};
use quick_xml::Reader;
use serde::de::value::{MapAccessDeserializer, MapDeserializer, SeqDeserializer};
use serde::de::{self, DeserializeOwned, IntoDeserializer, Visitor};
use serde::{forward_to_deserialize_any, Deserialize, Deserializer};
use serde_json::Value;

/// A field that is `None` when it is absent or of another shape, never an error.
#[derive(Debug, Deserialize)]
#[serde(from = "Value", bound = "T: DeserializeOwned")]
pub struct Lenient<T>(pub Option<T>);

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

/// An XML element, its attributes as children named `@..`; its text has that of the
/// markup in it.
#[derive(Default)]
pub(crate) struct Element {
    name: String,
    text: String,
    children: Vec<Element>,
}

/// Markup nested deeper than this is only its text.
const MAX_DEPTH: usize = 16;

/// Each XML element among `names`, at any depth; broken XML is an error in its place.
pub(crate) fn elements(xml: &[u8], names: &[&str]) -> Vec<Result<Element, String>> {
    let mut reader = Reader::from_reader(xml);
    let (mut out, mut error_at) = (Vec::new(), None);
    // The elements being read, and how many tags are open below the deepest.
    let (mut open, mut below) = (Vec::<Element>::new(), 0);
    loop {
        match reader.read_event() {
            Ok(Event::Start(_)) if open.len() == MAX_DEPTH => below += 1,
            Ok(Event::End(_)) if below > 0 => below -= 1,
            Ok(Event::Start(e)) => {
                let name = e.local_name();
                if !open.is_empty() || names.iter().any(|n| n.as_bytes() == name.as_ref()) {
                    open.push(Element::new(&e));
                }
            }
            Ok(Event::End(_)) => {
                let Some(mut done) = open.pop() else { continue };
                if let Some(parent) = open.last_mut() {
                    parent.text += &done.text;
                }
                done.text = done.text.trim().to_string();
                match open.last_mut() {
                    Some(parent) => parent.children.push(done),
                    None => out.push(Ok(done)),
                }
            }
            Ok(Event::Eof) => return out,
            Ok(event) => {
                let Some(top) = open.last_mut() else { continue };
                match event {
                    Event::Text(e) => top.text += &e.decode().unwrap_or_default(),
                    Event::CData(e) => top.text += &String::from_utf8_lossy(&e),
                    Event::GeneralRef(e) => push_ref(&e, &mut top.text),
                    // `<doi/>` says nothing, `<link href=".."/>` does.
                    Event::Empty(e) if e.attributes().next().is_some() => {
                        top.children.push(Element::new(&e));
                    }
                    _ => {}
                }
            }
            Err(e) => {
                out.push(Err(e.to_string()));
                if error_at.replace(reader.buffer_position()) == Some(reader.buffer_position()) {
                    return out;
                }
                open.clear();
                below = 0;
            }
        }
    }
}

impl Element {
    fn new(e: &BytesStart<'_>) -> Self {
        let utf8 = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
        let attributes = e.attributes().flatten().map(|a| {
            let raw = utf8(&a.value);
            Self {
                name: format!("@{}", utf8(a.key.as_ref())),
                text: unescape(&raw).map_or_else(|_| raw.clone(), Cow::into_owned),
                ..Default::default()
            }
        });
        Self {
            name: utf8(e.local_name().as_ref()),
            children: attributes.collect(),
            ..Default::default()
        }
    }

    pub(crate) fn read<T: DeserializeOwned>(&self) -> Result<T, de::value::Error> {
        T::deserialize(Same(vec![self]))
    }
}

/// Elements of one name: a list of them, or a struct with the children of all, or
/// the text of the last. `$text` is its text, `$value` its children in order.
#[derive(Clone, Default)]
struct Same<'a>(Vec<&'a Element>);

impl<'de> Deserializer<'de> for Same<'de> {
    type Error = de::value::Error;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        visitor.visit_str(self.0.last().map_or("", |e| &e.text))
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        visitor.visit_some(self)
    }

    fn deserialize_unit<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        visitor.visit_unit()
    }

    fn deserialize_seq<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        let each = self.0.into_iter().map(|e| Same(vec![e]));
        visitor.visit_seq(SeqDeserializer::new(each))
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _: &'static str,
        _: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        let mut fields = BTreeMap::from([("$text", self.clone())]);
        for child in self.0.iter().flat_map(|e| &e.children) {
            for name in [child.name.as_str(), "$value"] {
                fields.entry(name).or_default().0.push(child);
            }
        }
        visitor.visit_map(MapDeserializer::new(fields.into_iter()))
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _: &'static str,
        _: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        let name = self.0.last().map_or("", |e| &e.name);
        let map = MapDeserializer::new(std::iter::once((name, self.clone())));
        visitor.visit_enum(MapAccessDeserializer::new(map))
    }

    forward_to_deserialize_any! {
        bool i8 i16 i32 i64 u8 u16 u32 u64 f32 f64 char str string bytes byte_buf
        unit_struct newtype_struct tuple tuple_struct map identifier ignored_any
    }
}

impl<'de> IntoDeserializer<'de> for Same<'de> {
    type Deserializer = Self;
    fn into_deserializer(self) -> Self {
        self
    }
}

/// Resolve a numeric reference, or a named one XML or (commonly) HTML defines, into
/// `text`; another is dropped.
fn push_ref(e: &BytesRef<'_>, text: &mut String) {
    if let Ok(Some(c)) = e.resolve_char_ref() {
        return text.push(c);
    }
    let name = e.decode().unwrap_or_default();
    text.push_str(match name.as_ref() {
        "nbsp" => "\u{00A0}",
        "mdash" => "\u{2014}",
        "ndash" => "\u{2013}",
        "hellip" => "\u{2026}",
        "rsquo" => "\u{2019}",
        "lsquo" => "\u{2018}",
        "ldquo" => "\u{201C}",
        "rdquo" => "\u{201D}",
        name => resolve_predefined_entity(name).unwrap_or_default(),
    });
}
