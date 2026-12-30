//! Minimal, bounded XML element tree built on `quick-xml`, so the preview converters can walk
//! WordprocessingML, OpenDocument, DrawingML and XHTML structurally instead of as event streams.
//!
//! Names are stored by local name (namespace prefixes dropped) because producers pick arbitrary
//! prefixes. Node count and depth are capped so hostile documents cannot exhaust memory or the
//! stack of the recursive converters.

use anyhow::bail;
use quick_xml::Reader as XmlReader;
use quick_xml::events::{BytesStart, Event};

use crate::reader::append_xml_general_ref;

/// Hard cap on element + text nodes per parsed part.
const MAX_NODES: usize = 1_500_000;
/// Hard cap on element nesting depth (converters recurse along it).
pub(crate) const MAX_DEPTH: usize = 200;

#[derive(Debug, Clone, Default)]
pub(crate) struct Element {
    /// Local name, e.g. `p` for `<w:p>`.
    pub name: String,
    /// `(local name, value)` pairs with entities resolved.
    pub attrs: Vec<(String, String)>,
    pub children: Vec<Node>,
}

#[derive(Debug, Clone)]
pub(crate) enum Node {
    Element(Element),
    Text(String),
}

impl Element {
    pub fn attr(&self, local: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k == local)
            .map(|(_, v)| v.as_str())
    }

    pub fn elements(&self) -> impl Iterator<Item = &Element> {
        self.children.iter().filter_map(|c| match c {
            Node::Element(e) => Some(e),
            Node::Text(_) => None,
        })
    }

    pub fn child(&self, local: &str) -> Option<&Element> {
        self.elements().find(|e| e.name == local)
    }

    pub fn children_named<'a>(&'a self, local: &'a str) -> impl Iterator<Item = &'a Element> + 'a {
        self.elements().filter(move |e| e.name == local)
    }

    /// Depth-first search for the first descendant (not self) named `local`.
    pub fn find(&self, local: &str) -> Option<&Element> {
        self.find_depth(local, 0)
    }

    fn find_depth(&self, local: &str, depth: usize) -> Option<&Element> {
        if depth > MAX_DEPTH {
            return None;
        }
        for e in self.elements() {
            if e.name == local {
                return Some(e);
            }
            if let Some(found) = e.find_depth(local, depth + 1) {
                return Some(found);
            }
        }
        None
    }

    /// Collects every descendant named `local` (depth-first, document order).
    pub fn find_all<'a>(&'a self, local: &str, out: &mut Vec<&'a Element>) {
        self.find_all_depth(local, out, 0);
    }

    fn find_all_depth<'a>(&'a self, local: &str, out: &mut Vec<&'a Element>, depth: usize) {
        if depth > MAX_DEPTH {
            return;
        }
        for e in self.elements() {
            if e.name == local {
                out.push(e);
            }
            e.find_all_depth(local, out, depth + 1);
        }
    }

    /// Concatenated text of all descendant text nodes.
    pub fn text(&self) -> String {
        let mut out = String::new();
        self.text_into(&mut out, 0);
        out
    }

    fn text_into(&self, out: &mut String, depth: usize) {
        if depth > MAX_DEPTH {
            return;
        }
        for c in &self.children {
            match c {
                Node::Text(t) => out.push_str(t),
                Node::Element(e) => e.text_into(out, depth + 1),
            }
        }
    }
}

pub(crate) fn local_name(raw: &str) -> &str {
    raw.rsplit(':').next().unwrap_or(raw)
}

fn element_from_start(e: &BytesStart<'_>) -> Element {
    let name = local_name(e.name().as_ref()).to_string();
    let mut attrs = Vec::new();
    for attr in e.attributes().with_checks(false).flatten() {
        let key = attr.key.as_ref();
        // Keep namespace declarations out of the attribute list.
        if key == "xmlns" || key.starts_with("xmlns:") {
            continue;
        }
        let value = attr
            .normalized_value(quick_xml::XmlVersion::Implicit1_0)
            .map(|v| v.into_owned())
            .unwrap_or_else(|_| attr.value.clone().into_owned());
        attrs.push((local_name(key).to_string(), value));
    }
    Element {
        name,
        attrs,
        children: Vec::new(),
    }
}

/// Resolves the handful of HTML named entities XHTML (EPUB) content commonly uses beyond the five
/// predefined XML ones.
fn resolve_html_entity(name: &str) -> Option<&'static str> {
    Some(match name {
        "nbsp" => "\u{a0}",
        "ensp" => "\u{2002}",
        "emsp" => "\u{2003}",
        "thinsp" => "\u{2009}",
        "shy" => "\u{ad}",
        "mdash" => "—",
        "ndash" => "–",
        "hellip" => "…",
        "lsquo" => "‘",
        "rsquo" => "’",
        "ldquo" => "“",
        "rdquo" => "”",
        "laquo" => "«",
        "raquo" => "»",
        "bull" => "•",
        "middot" => "·",
        "copy" => "©",
        "reg" => "®",
        "trade" => "™",
        "deg" => "°",
        "times" => "×",
        "divide" => "÷",
        "euro" => "€",
        "pound" => "£",
        "sect" => "§",
        "para" => "¶",
        "dagger" => "†",
        "Dagger" => "‡",
        "prime" => "′",
        "Prime" => "″",
        "larr" => "←",
        "rarr" => "→",
        "uarr" => "↑",
        "darr" => "↓",
        "zwj" => "\u{200d}",
        "zwnj" => "\u{200c}",
        _ => return None,
    })
}

/// Parses `xml` into an element tree and returns the root element.
pub(crate) fn parse(xml: &str) -> anyhow::Result<Element> {
    let mut reader = XmlReader::from_str(xml);
    reader.config_mut().check_end_names = false;
    let mut buf = Vec::new();
    // Synthetic document node holding the real root (and stray top-level text, ignored).
    let mut stack: Vec<Element> = vec![Element::default()];
    let mut nodes = 0usize;

    let push_text = |stack: &mut Vec<Element>, text: &str| {
        if text.is_empty() {
            return;
        }
        let top = stack.last_mut().expect("document node");
        if let Some(Node::Text(prev)) = top.children.last_mut() {
            prev.push_str(text);
        } else {
            top.children.push(Node::Text(text.to_string()));
        }
    };

    loop {
        let ev = match reader.read_event_into(&mut buf) {
            Ok(ev) => ev,
            Err(e) => bail!("malformed XML: {e}"),
        };
        match ev {
            Event::Start(e) => {
                nodes += 1;
                if nodes > MAX_NODES {
                    bail!("XML part is too large to preview");
                }
                if stack.len() > MAX_DEPTH {
                    bail!("XML nesting is too deep to preview");
                }
                stack.push(element_from_start(&e));
            }
            Event::Empty(e) => {
                nodes += 1;
                if nodes > MAX_NODES {
                    bail!("XML part is too large to preview");
                }
                let el = element_from_start(&e);
                stack
                    .last_mut()
                    .expect("document node")
                    .children
                    .push(Node::Element(el));
            }
            Event::End(_) => {
                if stack.len() > 1 {
                    let done = stack.pop().expect("non-empty");
                    stack
                        .last_mut()
                        .expect("document node")
                        .children
                        .push(Node::Element(done));
                }
            }
            Event::Text(t) => {
                nodes += 1;
                let content = t.xml_content(quick_xml::XmlVersion::Implicit1_0);
                push_text(&mut stack, &content);
            }
            Event::CData(t) => {
                nodes += 1;
                let content = t.xml_content(quick_xml::XmlVersion::Implicit1_0);
                push_text(&mut stack, &content);
            }
            Event::GeneralRef(r) => {
                let mut s = String::new();
                append_xml_general_ref(&r, &mut s);
                if s.is_empty()
                    && let Some(v) =
                        resolve_html_entity(&r.xml_content(quick_xml::XmlVersion::Implicit1_0))
                {
                    s.push_str(v);
                }
                push_text(&mut stack, &s);
            }
            Event::Eof => break,
            _ => {}
        }
        buf.clear();
    }
    // Close anything left open by a truncated document.
    while stack.len() > 1 {
        let done = stack.pop().expect("non-empty");
        stack
            .last_mut()
            .expect("document node")
            .children
            .push(Node::Element(done));
    }
    let doc = stack.pop().expect("document node");
    doc.children
        .into_iter()
        .find_map(|c| match c {
            Node::Element(e) => Some(e),
            Node::Text(_) => None,
        })
        .ok_or_else(|| anyhow::anyhow!("XML part has no root element"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_local_names_attributes_and_entities() {
        let root = parse(
            r#"<?xml version="1.0"?><w:document xmlns:w="urn:w"><w:body><w:p w:id="a&amp;b"><w:t>Fish &amp; chips&nbsp;&#x263A;</w:t></w:p><w:br/></w:body></w:document>"#,
        )
        .unwrap();
        assert_eq!(root.name, "document");
        let body = root.child("body").unwrap();
        let p = body.child("p").unwrap();
        assert_eq!(p.attr("id"), Some("a&b"));
        assert_eq!(p.text(), "Fish & chips\u{a0}☺");
        assert!(body.child("br").is_some());
        assert!(root.attrs.is_empty(), "namespace declarations are dropped");
    }

    #[test]
    fn rejects_overly_deep_nesting() {
        let xml = format!(
            "{}{}",
            "<a>".repeat(MAX_DEPTH + 5),
            "</a>".repeat(MAX_DEPTH + 5)
        );
        assert!(parse(&xml).is_err());
    }
}
