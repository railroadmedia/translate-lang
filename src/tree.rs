//! A lang file's contents as an ordered tree: read from JSON (a Laravel PHP file is turned into JSON by `php` first),
//! flattened into the keys and English sent to the service, rebuilt with the translations, and written back as a
//! Laravel PHP array or as JSON in the source's order.

use std::fmt::{self, Write};

use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde::ser::{Serialize, SerializeMap, SerializeSeq, Serializer};
use serde_json::Value;

#[derive(Clone, Debug, PartialEq)]
pub enum Node {
    Text(String),
    /// A number, bool or null: copied as it is, never translated.
    Other(Value),
    Map(Vec<(String, Node)>),
    List(Vec<Node>),
}

impl<'de> Deserialize<'de> for Node {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Node;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a lang file value")
            }
            fn visit_str<E>(self, s: &str) -> Result<Node, E> {
                Ok(Node::Text(s.into()))
            }
            fn visit_string<E>(self, s: String) -> Result<Node, E> {
                Ok(Node::Text(s))
            }
            fn visit_bool<E>(self, b: bool) -> Result<Node, E> {
                Ok(Node::Other(b.into()))
            }
            fn visit_i64<E>(self, n: i64) -> Result<Node, E> {
                Ok(Node::Other(n.into()))
            }
            fn visit_u64<E>(self, n: u64) -> Result<Node, E> {
                Ok(Node::Other(n.into()))
            }
            fn visit_f64<E>(self, n: f64) -> Result<Node, E> {
                Ok(Node::Other(n.into()))
            }
            fn visit_unit<E>(self) -> Result<Node, E> {
                Ok(Node::Other(Value::Null))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<Node, A::Error> {
                let mut items = vec![];
                while let Some(n) = a.next_element()? {
                    items.push(n);
                }
                Ok(Node::List(items))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut a: A) -> Result<Node, A::Error> {
                let mut entries = vec![];
                while let Some(entry) = a.next_entry()? {
                    entries.push(entry);
                }
                Ok(Node::Map(entries))
            }
        }
        d.deserialize_any(V)
    }
}

impl Serialize for Node {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Node::Text(t) => s.serialize_str(t),
            Node::Other(v) => v.serialize(s),
            Node::Map(entries) => {
                let mut m = s.serialize_map(Some(entries.len()))?;
                for (k, v) in entries {
                    m.serialize_entry(k, v)?;
                }
                m.end()
            }
            Node::List(items) => {
                let mut l = s.serialize_seq(Some(items.len()))?;
                for v in items {
                    l.serialize_element(v)?;
                }
                l.end()
            }
        }
    }
}

/// One path segment of a key: a `.` or `\` in it is escaped, so `{"a.b": …}` and `{"a": {"b": …}}` differ.
fn segment(s: &str) -> String {
    s.replace('\\', "\\\\").replace('.', "\\.")
}

/// `key` with `part` appended; a single-file source's keys have no file part, so they start with the first segment.
fn child(key: &str, part: &str) -> String {
    if key.is_empty() {
        part.into()
    } else {
        format!("{key}.{part}")
    }
}

/// Every non-empty text under `node` as (key, English), in file order; `prefix` is the file's own key part.
pub fn flatten(prefix: &str, node: &Node) -> Vec<(String, String)> {
    let mut out = vec![];
    walk(prefix, node, &mut out);
    out
}

fn walk(key: &str, node: &Node, out: &mut Vec<(String, String)>) {
    match node {
        Node::Text(t) if !t.trim().is_empty() => out.push((key.into(), t.clone())),
        Node::Text(_) | Node::Other(_) => {}
        Node::Map(entries) => {
            for (k, v) in entries {
                walk(&child(key, &segment(k)), v, out)
            }
        }
        Node::List(items) => {
            for (i, v) in items.iter().enumerate() {
                walk(&child(key, &i.to_string()), v, out)
            }
        }
    }
}

/// The source with each text replaced by `translated(key)`. A text without a translation is left out, so the app falls
/// back to the source language for it; so is a map or list emptied that way (an empty one in the source is kept). A
/// list stays whole or goes: dropping one item would shift the rest.
pub fn rebuild(
    prefix: &str,
    node: &Node,
    translated: &impl Fn(&str) -> Option<String>,
) -> Option<Node> {
    match node {
        Node::Text(t) if t.trim().is_empty() => Some(node.clone()),
        Node::Text(_) => translated(prefix).map(Node::Text),
        Node::Other(_) => Some(node.clone()),
        Node::Map(entries) => {
            let kept: Vec<(String, Node)> = entries
                .iter()
                .filter_map(|(k, v)| {
                    rebuild(&child(prefix, &segment(k)), v, translated).map(|n| (k.clone(), n))
                })
                .collect();
            (entries.is_empty() || !kept.is_empty()).then_some(Node::Map(kept))
        }
        Node::List(items) => items
            .iter()
            .enumerate()
            .map(|(i, v)| rebuild(&child(prefix, &i.to_string()), v, translated))
            .collect::<Option<Vec<_>>>()
            .map(Node::List),
    }
}

/// Every key under `node` that `source` doesn't have, for the parity check.
pub fn extra_keys(prefix: &str, node: &Node, source: &Node) -> Vec<String> {
    let mut out = vec![];
    match (node, source) {
        (Node::Map(entries), Node::Map(src)) => {
            for (k, v) in entries {
                let key = child(prefix, &segment(k));
                match src.iter().find(|(sk, _)| sk == k) {
                    Some((_, sv)) => out.extend(extra_keys(&key, v, sv)),
                    None => out.push(key),
                }
            }
        }
        (Node::List(items), Node::List(src)) => {
            for (i, v) in items.iter().enumerate() {
                let key = child(prefix, &i.to_string());
                match src.get(i) {
                    Some(sv) => out.extend(extra_keys(&key, v, sv)),
                    None => out.push(key),
                }
            }
        }
        (Node::Map(_) | Node::List(_), _) | (_, Node::Map(_) | Node::List(_)) => {
            out.push(prefix.into())
        }
        _ => {}
    }
    out
}

fn php_string(s: &str) -> String {
    format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
}

fn php_value(node: &Node, depth: usize, out: &mut String) {
    let pad = "    ".repeat(depth + 1);
    match node {
        Node::Text(t) => out.push_str(&php_string(t)),
        Node::Other(Value::Null) => out.push_str("null"),
        Node::Other(v) => out.push_str(&v.to_string()),
        Node::Map(e) if e.is_empty() => out.push_str("[]"),
        Node::List(e) if e.is_empty() => out.push_str("[]"),
        Node::Map(entries) => {
            out.push_str("[\n");
            for (k, v) in entries {
                let key = match k.parse::<i64>() {
                    Ok(n) if n.to_string() == *k => k.clone(),
                    _ => php_string(k),
                };
                let _ = write!(out, "{pad}{key} => ");
                php_value(v, depth + 1, out);
                out.push_str(",\n");
            }
            let _ = write!(out, "{}]", "    ".repeat(depth));
        }
        Node::List(items) => {
            out.push_str("[\n");
            for v in items {
                out.push_str(&pad);
                php_value(v, depth + 1, out);
                out.push_str(",\n");
            }
            let _ = write!(out, "{}]", "    ".repeat(depth));
        }
    }
}

/// A Laravel lang file returning `node`, laid out as Pint leaves it.
pub fn to_php(node: &Node) -> String {
    let mut out = String::from("<?php\n\nreturn ");
    php_value(node, 0, &mut out);
    out.push_str(";\n");
    out
}

/// A JSON lang file: two-space indent, the source's key order, unescaped Unicode, a final newline.
pub fn to_json(node: &Node) -> String {
    let mut s = serde_json::to_string_pretty(node).expect("a tree always serializes");
    s.push('\n');
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &str) -> Node {
        serde_json::from_str(s).unwrap()
    }

    #[test]
    fn keeps_the_source_order_and_flattens_texts_with_escaped_dots() {
        let n = parse(r#"{"z":"Zed","a":{"b.c":"Dot","d":["One","Two"],"n":3,"e":""},"empty":[]}"#);
        assert_eq!(
            flatten("f", &n),
            [
                ("f.z", "Zed"),
                ("f.a.b\\.c", "Dot"),
                ("f.a.d.0", "One"),
                ("f.a.d.1", "Two"),
            ]
            .map(|(k, v)| (k.to_string(), v.to_string()))
        );
    }

    #[test]
    fn rebuild_leaves_out_untranslated_texts_and_maps_and_lists_left_without_them() {
        let n = parse(r#"{"a":"A","b":"B","m":{"x":"X"},"l":["One","Two"],"n":3,"custom":{}}"#);
        let got = rebuild("f", &n, &|k: &str| {
            ["f.a", "f.l.0"].contains(&k).then(|| format!("es {k}"))
        })
        .unwrap();
        assert_eq!(got, parse(r#"{"a":"es f.a","n":3,"custom":{}}"#));
        assert_eq!(rebuild("f", &parse(r#"{"a":"A"}"#), &|_: &str| None), None);
    }

    #[test]
    fn writes_laravel_php_as_pint_does() {
        let n = parse(
            r#"{"failed":"It's a \\ test","between":{"numeric":"Between :min and :max."},"custom":{},"0":"zero","list":["a"],"n":2,"t":true,"z":null}"#,
        );
        assert_eq!(
            to_php(&n),
            "<?php\n\nreturn [\n    'failed' => 'It\\'s a \\\\ test',\n    'between' => [\n        'numeric' => 'Between :min and :max.',\n    ],\n    'custom' => [],\n    0 => 'zero',\n    'list' => [\n        'a',\n    ],\n    'n' => 2,\n    't' => true,\n    'z' => null,\n];\n"
        );
    }

    #[test]
    fn writes_json_in_source_order() {
        assert_eq!(
            to_json(&parse(r#"{"b":"Más","a":{"c":"x"}}"#)),
            "{\n  \"b\": \"Más\",\n  \"a\": {\n    \"c\": \"x\"\n  }\n}\n"
        );
    }

    #[test]
    fn extra_keys_finds_what_the_source_lacks() {
        let src = parse(r#"{"a":"A","m":{"x":"X"},"l":["One"]}"#);
        let target = parse(r#"{"a":"a","m":{"x":"x","y":"y"},"l":["uno","dos"],"gone":"g"}"#);
        assert_eq!(extra_keys("f", &target, &src), ["f.m.y", "f.l.1", "f.gone"]);
        assert!(extra_keys("f", &parse(r#"{"a":"a"}"#), &src).is_empty());
    }

    #[test]
    fn a_single_file_source_has_keys_without_a_file_part() {
        let n = parse(r#"{"a":"A","m":{"x":"X"},"l":["One"]}"#);
        let keys: Vec<String> = flatten("", &n).into_iter().map(|(k, _)| k).collect();
        assert_eq!(keys, ["a", "m.x", "l.0"]);
        assert_eq!(
            rebuild("", &n, &|k: &str| (k == "m.x").then(|| "equis".into())),
            Some(parse(r#"{"m":{"x":"equis"}}"#))
        );
        assert_eq!(extra_keys("", &parse(r#"{"b":"B"}"#), &n), ["b"]);
    }
}
