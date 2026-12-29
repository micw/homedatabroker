//! Ordered, marked YAML without implicit scalar conversions.

use std::collections::HashMap;

use saphyr_parser::{Event, Marker, Parser, StrInput};

const MAX_DEPTH: usize = 64;
const TREE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct Node {
    pub line: usize,
    pub column: usize,
    pub kind: Kind,
    from_alias: bool,
}

#[derive(Clone, Debug)]
pub enum Kind {
    Scalar(String),
    Sequence(Vec<Node>),
    Mapping(Vec<(Node, Node)>),
}

#[derive(Clone, Debug)]
pub struct ParseError {
    pub line: usize,
    pub column: usize,
    pub message: &'static str,
}

fn error(mark: Marker, message: &'static str) -> ParseError {
    ParseError {
        line: mark.line(),
        column: mark.col() + 1,
        message,
    }
}

pub fn parse(input: &str) -> Result<Node, ParseError> {
    let mut reader = Reader {
        events: Parser::new_from_str(input),
        anchors: HashMap::new(),
        remaining: TREE_BYTES,
    };
    let mut root = None;
    loop {
        let (event, mark) = reader.next()?;
        match event {
            Event::StreamStart | Event::DocumentEnd => (),
            Event::DocumentStart(_) if root.is_none() => {
                let first = reader.next()?;
                root = Some(reader.node(first, 1)?);
            }
            Event::StreamEnd => {
                return root.ok_or_else(|| error(mark, "expected one YAML document"));
            }
            _ => return Err(error(mark, "expected one YAML document")),
        }
    }
}

struct Reader<'a> {
    events: Parser<'a, StrInput<'a>>,
    anchors: HashMap<usize, Node>,
    remaining: usize,
}

impl<'a> Reader<'a> {
    fn next(&mut self) -> Result<(Event<'a>, Marker), ParseError> {
        match self.events.next() {
            Some(Ok((event, span))) => Ok((event, span.start)),
            Some(Err(e)) => Err(error(*e.marker(), "invalid YAML")),
            None => Err(error(Marker::new(0, 1, 0), "unexpected end of YAML")),
        }
    }

    fn node(
        &mut self,
        (event, mark): (Event<'a>, Marker),
        depth: usize,
    ) -> Result<Node, ParseError> {
        if depth > MAX_DEPTH {
            return Err(error(mark, "YAML nesting limit exceeded"));
        }
        let (kind, anchor) = match event {
            Event::Scalar(text, _, id, _) => (Kind::Scalar(text.into_owned()), id),
            Event::SequenceStart(id, _) => {
                let mut items = Vec::new();
                loop {
                    let item = self.next()?;
                    if matches!(item.0, Event::SequenceEnd) {
                        break;
                    }
                    items.push(self.node(item, depth + 1)?);
                }
                (Kind::Sequence(items), id)
            }
            Event::MappingStart(id, _) => {
                let mut entries = Vec::new();
                loop {
                    let key = self.next()?;
                    if matches!(key.0, Event::MappingEnd) {
                        break;
                    }
                    let key = self.node(key, depth + 1)?;
                    let value = self.next()?;
                    entries.push((key, self.node(value, depth + 1)?));
                }
                (Kind::Mapping(entries), id)
            }
            Event::Alias(id) => {
                // Only completed nodes are registered, ruling out cycles.
                let target = self
                    .anchors
                    .get(&id)
                    .ok_or_else(|| error(mark, "recursive YAML alias"))?;
                target.reserve_copy(&mut self.remaining, depth, mark)?;
                return Ok(Node {
                    line: mark.line(),
                    column: mark.col() + 1,
                    kind: target.kind.clone(),
                    from_alias: true,
                });
            }
            _ => return Err(error(mark, "expected YAML value")),
        };
        let node = Node {
            line: mark.line(),
            column: mark.col() + 1,
            kind,
            from_alias: false,
        };
        node.reserve(&mut self.remaining, mark)?;
        if anchor != 0 {
            node.reserve_copy(&mut self.remaining, depth, mark)?;
            self.anchors.insert(anchor, node.clone());
        }
        Ok(node)
    }
}

impl Node {
    /// A key can be an alias to a secret or a mistyped `password:value` pair.
    /// Only echo literal identifier-shaped keys in diagnostic paths.
    pub fn diagnostic_key(&self) -> &str {
        if let Kind::Scalar(name) = &self.kind
            && !self.from_alias
            && (1..=80).contains(&name.len())
            && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
        {
            name
        } else {
            "<key>"
        }
    }

    fn reserve(&self, remaining: &mut usize, mark: Marker) -> Result<(), ParseError> {
        let text = match &self.kind {
            Kind::Scalar(s) => s.len(),
            _ => 0,
        };
        *remaining = remaining
            .checked_sub(size_of::<Node>() + text)
            .ok_or_else(|| error(mark, "YAML tree size limit exceeded"))?;
        Ok(())
    }

    // Charge both anchor storage and alias expansion before cloning any subtree.
    fn reserve_copy(
        &self,
        remaining: &mut usize,
        depth: usize,
        mark: Marker,
    ) -> Result<(), ParseError> {
        if depth > MAX_DEPTH {
            return Err(error(mark, "YAML nesting limit exceeded"));
        }
        self.reserve(remaining, mark)?;
        match &self.kind {
            Kind::Scalar(_) => (),
            Kind::Sequence(items) => {
                for item in items {
                    item.reserve_copy(remaining, depth + 1, mark)?;
                }
            }
            Kind::Mapping(entries) => {
                for (key, value) in entries {
                    key.reserve_copy(remaining, depth + 1, mark)?;
                    value.reserve_copy(remaining, depth + 1, mark)?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_repeated_keys_and_untyped_scalar_text() {
        let Kind::Mapping(entries) = parse("x: 001.00\nx: false").unwrap().kind else {
            panic!()
        };
        assert_eq!(entries.len(), 2);
        assert!(matches!(&entries[0].1.kind, Kind::Scalar(s) if s == "001.00"));
        let (key, value) = &entries[1];
        assert_eq!((key.line, key.column), (2, 1));
        assert_eq!((value.line, value.column), (2, 4));
        assert!(matches!(&value.kind, Kind::Scalar(s) if s == "false"));
    }

    #[test]
    fn aliases_mark_the_use_and_preserve_descendant_locations() {
        let input = "- &s 01\n- &m {x: *s}\n- &l [*m]\n- *l";
        let Kind::Sequence(items) = parse(input).unwrap().kind else {
            panic!()
        };
        assert_eq!((items[3].line, items[3].column), (4, 3));
        let Kind::Sequence(list) = &items[3].kind else {
            panic!()
        };
        let Kind::Mapping(map) = &list[0].kind else {
            panic!()
        };
        assert_eq!((map[0].1.line, map[0].1.column), (2, 10));
        assert!(matches!(&map[0].1.kind, Kind::Scalar(s) if s == "01"));
    }

    #[test]
    fn rejects_empty_streams_extra_documents_cycles_and_syntax_errors() {
        for input in ["", "{}\n---\n{}", "&a [*a]", "*missing", "x: [SECRET"] {
            let err = parse(input).unwrap_err();
            assert!(!format!("{err:?}").contains("SECRET"));
            assert!(err.line > 0 && err.column > 0);
        }
    }

    #[test]
    fn bounds_depth_even_for_shallow_alias_chains() {
        let mut input = String::from("- &a [x]\n");
        input.push_str(&"- &b [*a]\n- &a [*b]\n".repeat(MAX_DEPTH / 2));
        assert_eq!(
            parse(&input).unwrap_err().message,
            "YAML nesting limit exceeded"
        );
        assert!(
            parse(&format!(
                "{}x{}",
                "[".repeat(MAX_DEPTH),
                "]".repeat(MAX_DEPTH)
            ))
            .is_err()
        );
    }

    #[test]
    fn bounds_collection_amplification_even_without_scalar_text() {
        let input = format!("- &a []\n{}", "- &b [*a, *a]\n- &a [*b, *b]\n".repeat(10));
        assert_eq!(
            parse(&input).unwrap_err().message,
            "YAML tree size limit exceeded"
        );
    }

    #[test]
    fn charges_scalar_bytes_for_every_alias() {
        let input = format!("- &a {}\n{}", "x".repeat(65536), "- *a\n".repeat(128));
        assert_eq!(
            parse(&input).unwrap_err().message,
            "YAML tree size limit exceeded"
        );
    }
}
