// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! A reader of the small XML documents that S3 answers: a `ListObjectsV2` page and
//! an error.
//!
//! It reads elements, their text, character and entity references, CDATA sections,
//! comments and processing instructions; it ignores attributes and namespace
//! prefixes and refuses a document type declaration, an unknown entity, mismatched
//! tags and nesting deeper than [`DEEPEST`].

/// The deepest nesting of elements that is read. An S3 answer nests three deep.
const DEEPEST: usize = 32;

/// An element: its local name, its child elements in order, and its text.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Element {
    /// The name, without a namespace prefix.
    pub(crate) name: String,
    /// The child elements, in order.
    pub(crate) children: Vec<Element>,
    /// The text directly inside it, references decoded.
    pub(crate) text: String,
}

impl Element {
    /// The first child named `name`.
    pub(crate) fn child(
        &self,
        name: &str,
    ) -> Option<&Self> {
        self.children.iter().find(|child| child.name == name)
    }

    /// The children named `name`, in order.
    pub(crate) fn children_named<'element>(
        &'element self,
        name: &'element str,
    ) -> impl Iterator<Item = &'element Self> {
        self.children.iter().filter(move |child| child.name == name)
    }

    /// The text of the first child named `name`.
    pub(crate) fn child_text(
        &self,
        name: &str,
    ) -> Option<&str> {
        self.child(name).map(|child| child.text.as_str())
    }
}

/// The root element of `document`, or `None` when it is not a document that this
/// reader reads.
pub(crate) fn parse(document: &str) -> Option<Element> {
    let mut stack: Vec<Element> = Vec::new();
    let mut root: Option<Element> = None;
    let mut position: usize = 0;
    while let Some(rest) = document.get(position..) {
        if rest.is_empty() {
            break;
        }
        let used = if let Some(after) = rest.strip_prefix("<?") {
            after.find("?>")?.checked_add(4)?
        } else if let Some(after) = rest.strip_prefix("<!--") {
            after.find("-->")?.checked_add(7)?
        } else if let Some(after) = rest.strip_prefix("<![CDATA[") {
            let end = after.find("]]>")?;
            stack.last_mut()?.text.push_str(after.get(..end)?);
            end.checked_add(12)?
        } else if rest.starts_with("<!") {
            return None;
        } else if let Some(after) = rest.strip_prefix("</") {
            let end = after.find('>')?;
            let name = local_name(after.get(..end)?.trim());
            let closed = stack.pop()?;
            if closed.name != name {
                return None;
            }
            attach(&mut stack, &mut root, closed)?;
            end.checked_add(3)?
        } else if let Some(after) = rest.strip_prefix('<') {
            let end = tag_end(after)?;
            let inside = after.get(..end)?;
            let (inside, empty) = inside
                .strip_suffix('/')
                .map_or((inside, false), |inside| (inside, true));
            let name = local_name(
                inside
                    .split(|character: char| character.is_ascii_whitespace())
                    .next()?,
            );
            if name.is_empty() || stack.len() >= DEEPEST {
                return None;
            }
            let element = Element {
                name: name.to_owned(),
                ..Element::default()
            };
            if empty {
                attach(&mut stack, &mut root, element)?;
            } else {
                stack.push(element);
            }
            end.checked_add(2)?
        } else {
            let end = rest.find('<').unwrap_or(rest.len());
            let text = rest.get(..end)?;
            match stack.last_mut() {
                Some(open) => open.text.push_str(&decode_references(text)?),
                None if text.trim().is_empty() => {},
                None => return None,
            }
            end
        };
        position = position.checked_add(used)?;
    }
    if stack.is_empty() { root } else { None }
}

/// Add the closed element `element` to its parent, the top of `stack`, or make it
/// the root; `None` when there is a root already.
fn attach(
    stack: &mut [Element],
    root: &mut Option<Element>,
    element: Element,
) -> Option<()> {
    if let Some(parent) = stack.last_mut() {
        parent.children.push(element);
        Some(())
    } else if root.is_none() {
        *root = Some(element);
        Some(())
    } else {
        None
    }
}

/// The offset of the `>` that ends the tag whose inside starts `text`, skipping
/// a `>` inside a quoted attribute value.
fn tag_end(text: &str) -> Option<usize> {
    let mut quote: Option<char> = None;
    for (offset, character) in text.char_indices() {
        match (quote, character) {
            (None, '>') => return Some(offset),
            (None, '"' | '\'') => quote = Some(character),
            (Some(open), _) if open == character => quote = None,
            _ => {},
        }
    }
    None
}

/// `name` without its namespace prefix.
fn local_name(name: &str) -> &str {
    name.rsplit_once(':').map_or(name, |(_, local)| local)
}

/// `text` with its character and entity references decoded; `None` when it holds
/// an unknown entity or a reference to no character.
fn decode_references(text: &str) -> Option<String> {
    let mut decoded = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('&') {
        decoded.push_str(rest.get(..start)?);
        let after = rest.get(start.checked_add(1)?..)?;
        let end = after.find(';')?;
        let reference = after.get(..end)?;
        let character = match reference {
            "lt" => '<',
            "gt" => '>',
            "amp" => '&',
            "quot" => '"',
            "apos" => '\'',
            _ => {
                let number = reference.strip_prefix('#')?;
                let value = match number.strip_prefix(['x', 'X']) {
                    Some(hexadecimal) => u32::from_str_radix(hexadecimal, 16).ok()?,
                    None => number.parse::<u32>().ok()?,
                };
                char::from_u32(value)?
            },
        };
        decoded.push(character);
        rest = after.get(end.checked_add(1)?..)?;
    }
    decoded.push_str(rest);
    Some(decoded)
}

/// Unit tests for the reader.
#[cfg(test)]
#[allow(clippy::disallowed_macros, reason = "test code: the tests assert")]
mod tests {
    use super::parse;

    /// A listing page reads with its namespace, declaration, references and CDATA.
    #[test]
    fn reads_a_listing() {
        let document = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<ListBucketResult \
                        xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Name>b</Name>\
                        <!-- a comment --><Contents><Key>a&amp;b &#x41;&#66;</Key>\
                        <ETag>&quot;abc&quot;</ETag><Size>3</Size></Contents>\
                        <Contents><Key><![CDATA[x<y]]></Key><Owner/></Contents>\
                        <IsTruncated>false</IsTruncated></ListBucketResult>";
        let root = parse(document).unwrap();
        assert_eq!(root.name, "ListBucketResult");
        let contents: Vec<_> = root.children_named("Contents").collect();
        assert_eq!(contents.len(), 2);
        assert_eq!(contents[0].child_text("Key"), Some("a&b AB"));
        assert_eq!(contents[0].child_text("ETag"), Some("\"abc\""));
        assert_eq!(contents[0].child_text("Size"), Some("3"));
        assert_eq!(contents[1].child_text("Key"), Some("x<y"));
        assert_eq!(contents[1].child_text("Owner"), Some(""));
        assert_eq!(root.child_text("IsTruncated"), Some("false"));
    }

    /// Mismatched tags, an unclosed element, two roots, a document type, an unknown
    /// entity and text outside the root are refused.
    #[test]
    fn refuses_what_it_does_not_read() {
        for document in [
            "<a><b></a></b>",
            "<a>",
            "<a/><b/>",
            "<!DOCTYPE a><a/>",
            "<a>&bogus;</a>",
            "text<a/>",
            "",
        ] {
            assert_eq!(parse(document), None, "{document}");
        }
        let mut deep = String::new();
        for _ in 0..40 {
            deep.push_str("<a>");
        }
        for _ in 0..40 {
            deep.push_str("</a>");
        }
        assert_eq!(parse(&deep), None);
    }
}
