//! What answers in XML have in common, whoever sends them.

use roxmltree::{Document, Node};
use starport_text::text;

/// Ignores namespaces, as not every server gives the right one, or any.
pub fn children<'a>(node: Node<'a, 'a>, name: &str) -> impl Iterator<Item = Node<'a, 'a>> {
    node.children().filter(move |child| child.tag_name().name() == name)
}

pub fn text<'a>(node: Node<'a, 'a>, name: &str) -> Option<&'a str> {
    children(node, name).next()?.text()
}

/// Checks that the answer is what was asked for, and says what is wrong if not. Anything can answer on
/// a port.
pub fn parse<'a>(answer: &'a str, expected: &str) -> Result<Document<'a>, String> {
    let document = Document::parse(answer).map_err(|error| error.to_string())?;
    match document.root_element().tag_name().name() {
        name if name == expected => Ok(document),
        tag_name => Err(text!("it answered with “{tag_name}”")),
    }
}
