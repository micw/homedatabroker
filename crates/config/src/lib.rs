//! Typed configuration from marked nodes. The application owns section dispatch.
//!
//! Invalid declarations fail at compile time, before any file is opened.
//!
//! ```compile_fail
//! #[derive(hdb_config::Config)]
//! struct Collision { device_id: String, #[config(rename = "deviceId")] other: String }
//! ```
//! ```compile_fail
//! #[derive(hdb_config::Config)]
//! struct Typo { #[config(defualt = 1.0)] power: f64 }
//! ```
//! ```compile_fail
//! #[derive(hdb_config::Config)]
//! struct WrongType { #[config(non_empty)] power: f64 }
//! ```

pub mod yaml;

pub use hdb_config_derive::Config;
use std::{
    collections::BTreeMap,
    fmt,
    path::{Path, PathBuf},
};
use yaml::{Kind, Node};

#[derive(Debug, Clone)]
pub struct Diagnostic {
    pub file: PathBuf,
    pub line: usize,
    pub column: usize,
    pub path: String,
    pub message: &'static str,
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}:{}:{}: {}: {}",
            self.file.to_string_lossy().escape_debug(),
            self.line,
            self.column,
            self.path,
            self.message
        )
    }
}

#[derive(Debug, Default)]
pub struct Errors(Vec<Diagnostic>);

impl Errors {
    pub fn push(&mut self, diagnostic: Diagnostic) {
        if self.0.len() < 100 {
            self.0.push(diagnostic);
        }
    }

    pub fn finish<T>(self, value: T) -> Result<T, Vec<Diagnostic>> {
        if self.0.is_empty() {
            Ok(value)
        } else {
            Err(self.0)
        }
    }
}

#[derive(Clone)]
pub struct Cursor<'a> {
    pub file: &'a Path,
    pub path: String,
    pub node: &'a Node,
}

impl<'a> Cursor<'a> {
    pub fn child(&self, node: &'a Node, path: String) -> Self {
        Self {
            file: self.file,
            path,
            node,
        }
    }

    pub fn error(&self, errors: &mut Errors, message: &'static str) {
        errors.push(Diagnostic {
            file: self.file.into(),
            line: self.node.line,
            column: self.node.column,
            path: self.path.clone(),
            message,
        });
    }

    pub fn scalar(&self, errors: &mut Errors) -> Option<&'a str> {
        if let Kind::Scalar(text) = &self.node.kind {
            Some(text)
        } else {
            self.error(errors, "expected a scalar");
            None
        }
    }

    pub fn items(&self, errors: &mut Errors) -> Option<&'a [Node]> {
        if let Kind::Sequence(items) = &self.node.kind {
            Some(items)
        } else {
            self.error(errors, "expected a list");
            None
        }
    }

    pub fn fields(self, errors: &mut Errors) -> Option<Fields<'a>> {
        let Kind::Mapping(pairs) = &self.node.kind else {
            self.error(errors, "expected a mapping");
            return None;
        };
        let mut entries = BTreeMap::new();
        for (k, v) in pairs {
            let Some(name) = self.child(k, self.path.clone()).scalar(errors) else {
                continue;
            };
            if entries.insert(name, (k, v)).is_some() {
                self.child(k, format!("{}.{}", self.path, k.diagnostic_key()))
                    .error(errors, "duplicate field");
            }
        }
        Some(Fields {
            parent: self,
            entries,
        })
    }
}

/// The `Option` return distinguishes failed decoding from a decoded optional field.
pub trait Config: Sized {
    fn decode(cursor: Cursor<'_>, errors: &mut Errors) -> Option<Self>;
    fn missing(cursor: Cursor<'_>, errors: &mut Errors) -> Option<Self> {
        cursor.error(errors, "missing required field");
        None
    }
}

/// Dispatch can consume common fields before delegating the remaining mapping.
pub trait Record: Sized {
    fn decode_fields(fields: Fields<'_>, errors: &mut Errors) -> Option<Self>;
}

pub struct Fields<'a> {
    parent: Cursor<'a>,
    entries: BTreeMap<&'a str, (&'a Node, &'a Node)>,
}

impl<'a> Fields<'a> {
    pub fn contains(&self, name: &str) -> bool {
        self.entries.contains_key(name)
    }

    /// A missing key has no mark of its own; point at its enclosing mapping.
    pub fn location(&self, name: &str) -> Cursor<'a> {
        let node = self.entries.get(name).map_or(self.parent.node, |(_, v)| *v);
        self.parent
            .child(node, format!("{}.{name}", self.parent.path))
    }

    /// Consume a field whose decoding depends on other fields of this record.
    pub fn take(&mut self, name: &str) -> Option<Cursor<'a>> {
        let (_, node) = self.entries.remove(name)?;
        Some(
            self.parent
                .child(node, format!("{}.{name}", self.parent.path)),
        )
    }

    pub fn read<T: Config>(&mut self, name: &str, errors: &mut Errors) -> Option<T> {
        match self.take(name) {
            Some(at) => T::decode(at, errors),
            None => T::missing(self.location(name), errors),
        }
    }

    pub fn read_or<T: Config>(
        &mut self,
        name: &str,
        errors: &mut Errors,
        default: impl FnOnce() -> T,
    ) -> Option<T> {
        if self.entries.contains_key(name) {
            self.read(name, errors)
        } else {
            Some(default())
        }
    }

    pub fn non_empty<T: Config + Collection>(
        &mut self,
        name: &str,
        errors: &mut Errors,
    ) -> Option<T> {
        let at = self.location(name);
        let value: T = self.read(name, errors)?;
        if value.empty() {
            at.error(errors, "must not be empty");
            None
        } else {
            Some(value)
        }
    }

    pub fn finish(self, errors: &mut Errors) {
        for (key, _) in self.entries.into_values() {
            self.parent
                .child(
                    key,
                    format!("{}.{}", self.parent.path, key.diagnostic_key()),
                )
                .error(errors, "unknown field");
        }
    }
}

pub trait Collection {
    fn empty(&self) -> bool;
}
impl Collection for String {
    fn empty(&self) -> bool {
        self.is_empty()
    }
}
impl<T> Collection for Vec<T> {
    fn empty(&self) -> bool {
        self.is_empty()
    }
}

impl Config for String {
    fn decode(c: Cursor<'_>, errors: &mut Errors) -> Option<Self> {
        Some(c.scalar(errors)?.to_owned())
    }
}
impl Config for bool {
    fn decode(c: Cursor<'_>, errors: &mut Errors) -> Option<Self> {
        match c.scalar(errors)? {
            "true" => Some(true),
            "false" => Some(false),
            _ => {
                c.error(errors, "expected true or false");
                None
            }
        }
    }
}
impl Config for f64 {
    fn decode(c: Cursor<'_>, errors: &mut Errors) -> Option<Self> {
        if let Ok(n) = c.scalar(errors)?.parse::<f64>()
            && n.is_finite()
        {
            return Some(n);
        }
        c.error(errors, "expected a finite number");
        None
    }
}
impl<T: Config> Config for Option<T> {
    fn missing(_: Cursor<'_>, _: &mut Errors) -> Option<Self> {
        Some(None)
    }
    fn decode(c: Cursor<'_>, errors: &mut Errors) -> Option<Self> {
        T::decode(c, errors).map(Some)
    }
}
/// String maps keep the exact spelling of scalar values, e.g. a channel `01`.
impl Config for BTreeMap<String, String> {
    fn decode(c: Cursor<'_>, errors: &mut Errors) -> Option<Self> {
        let fields = c.fields(errors)?;
        let mut result = BTreeMap::new();
        let count = fields.entries.len();
        for (name, (key, value)) in fields.entries {
            let at = fields.parent.child(
                value,
                format!("{}.{}", fields.parent.path, key.diagnostic_key()),
            );
            if let Some(text) = at.scalar(errors) {
                result.insert(name.to_owned(), text.to_owned());
            }
        }
        (result.len() == count).then_some(result)
    }
}

impl<T: Config> Config for Vec<T> {
    fn decode(c: Cursor<'_>, errors: &mut Errors) -> Option<Self> {
        let items = c.items(errors)?;
        let values: Vec<_> = items
            .iter()
            .enumerate()
            .filter_map(|(i, node)| T::decode(c.child(node, format!("{}[{i}]", c.path)), errors))
            .collect();
        (values.len() == items.len()).then_some(values)
    }
}
