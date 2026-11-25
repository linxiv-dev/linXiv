//! How replies read into the types their requests declare.

use std::ops::Deref;

use quick_xml::escape::{escape, resolve_predefined_entity};
use quick_xml::events::{BytesRef, Event};
use quick_xml::Reader;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::Value;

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

/// Each XML element among `names`, at any depth, as a `T`; what is malformed is an
/// error in its place. Markup inside `leaves` is reduced to its text, which serde
/// can't do: to it, inline tags split an element's text and lose their own.
pub(crate) fn elements<T: DeserializeOwned>(
    xml: &[u8],
    names: &[&str],
    leaves: &[&str],
) -> Vec<Result<T, String>> {
    let mut reader = Reader::from_reader(xml);
    reader.config_mut().expand_empty_elements = true;
    let (mut out, mut error_at) = (Vec::new(), None);
    // The element being copied, how many tags are open in it, and in its leaf.
    let (mut copy, mut open, mut in_leaf) = (String::new(), 0, 0);
    let mut text = String::new();
    loop {
        match reader.read_event() {
            Ok(Event::Text(e)) => text.push_str(&e.decode().unwrap_or_default()),
            Ok(Event::CData(e)) => text.push_str(&String::from_utf8_lossy(&e)),
            Ok(Event::GeneralRef(e)) => push_ref(&e, &mut text),
            Ok(Event::Start(_)) if in_leaf > 0 => in_leaf += 1,
            Ok(Event::End(_)) if in_leaf > 1 => in_leaf -= 1,
            Ok(Event::Start(e)) => {
                let name = String::from_utf8_lossy(e.local_name().into_inner()).into_owned();
                if open == 0 && !names.contains(&name.as_str()) {
                    continue;
                }
                if open > 0 {
                    copy += &escape(text.trim());
                }
                text.clear();
                copy += &format!("<{name}");
                for a in e.attributes().flatten() {
                    let key = String::from_utf8_lossy(a.key.as_ref());
                    let value = String::from_utf8_lossy(&a.value);
                    copy += &format!(" {key}=\"{}\"", escape(&*value));
                }
                copy += ">";
                open += 1;
                in_leaf = usize::from(leaves.contains(&name.as_str()));
            }
            Ok(Event::End(e)) if open > 0 => {
                copy += &escape(text.trim());
                text.clear();
                let name = e.local_name();
                copy += &format!("</{}>", String::from_utf8_lossy(name.as_ref()));
                (open, in_leaf) = (open - 1, 0);
                if open == 0 {
                    out.push(quick_xml::de::from_str(&copy).map_err(|e| e.to_string()));
                    copy.clear();
                }
            }
            Ok(Event::Eof) => return out,
            Ok(_) => {}
            Err(e) => {
                out.push(Err(e.to_string()));
                if error_at.replace(reader.buffer_position()) == Some(reader.buffer_position()) {
                    return out;
                }
                copy.clear();
                (open, in_leaf) = (0, 0);
            }
        }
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
