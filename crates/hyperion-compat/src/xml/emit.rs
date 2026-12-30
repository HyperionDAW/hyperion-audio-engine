//! The XML writer.
//!
//! Written from the layout of older project files and the character rules of XML 1.0 (W3C REC
//! 2008, sections 2.2 and 4.1). The prolog is built first; the tree is then walked without
//! recursion, one work item per element start, text child and element end. Each element carries
//! its depth, or `None` when the document has no line breaks. Text is copied in runs, and only
//! the characters that older files never hold literally are replaced by references.
//!
//! Layout seen in older files:
//! * a child element goes on a new line two spaces deeper than its parent, except right after a
//!   text child, where it continues that line and counts its depth from zero again;
//! * an end tag gets its own line at the element's depth unless the last child was text;
//! * once the pairs already on a line take more bytes than the wrap width, the next pair moves to
//!   a new line under the first pair (one column past the tag name);
//! * a one-line document has no line breaks, but an element after text still takes the "depth
//!   zero" form, so its pairs may be hung with spaces and its children indented.

use core::fmt::Write as _;

use super::chars::kept_literal;
use super::{XmlChild, XmlStyle, XmlTag};

/// One step of the walk.
enum Step<'t> {
    /// Start an element. `fresh_line` asks for a line break first.
    Open {
        element: &'t XmlTag,
        depth: Option<usize>,
        fresh_line: bool,
    },
    /// Copy a text child.
    Text(&'t str),
    /// End an element; `text_last` says whether its last child was text.
    Close {
        element: &'t XmlTag,
        depth: Option<usize>,
        text_last: bool,
    },
}

/// Writes the prolog, the tree and the final line break.
pub(super) fn document(root: &XmlTag, out: &mut String, format: &XmlStyle) {
    let line_break = format.line_break.as_deref();
    prolog(out, format, line_break);
    let layout = Layout {
        line_break: line_break.unwrap_or_default(),
        wrap: i64::from(format.wrap_after),
    };
    layout.tree(root, line_break.map(|_| 0), out);
    if let Some(end) = line_break {
        out.push_str(end);
    }
}

/// The XML declaration (or the custom header) and the DOCTYPE. After the declaration comes an
/// empty line, after the DOCTYPE a line break; a one-line document uses one space for both.
fn prolog(out: &mut String, format: &XmlStyle, line_break: Option<&str>) {
    let separate = |out: &mut String, breaks: usize| match line_break {
        Some(end) => (0..breaks).for_each(|_| out.push_str(end)),
        None => out.push(' '),
    };
    let declaration = if !format.prolog.is_empty() {
        Some(format.prolog.clone())
    } else if format.declaration {
        let encoding = Some(format.encoding_name.as_str())
            .filter(|named| !named.is_empty())
            .unwrap_or("UTF-8");
        Some(format!("<?xml version=\"1.0\" encoding=\"{encoding}\"?>"))
    } else {
        None
    };
    if let Some(declaration) = declaration {
        out.push_str(&declaration);
        separate(out, 2);
    }
    if !format.doctype.is_empty() {
        out.push_str(&format.doctype);
        separate(out, 1);
    }
}

struct Layout<'f> {
    /// Empty for one-line documents.
    line_break: &'f str,
    wrap: i64,
}

impl Layout<'_> {
    fn tree(&self, root: &XmlTag, depth: Option<usize>, out: &mut String) {
        let mut pending = vec![Step::Open {
            element: root,
            depth,
            fresh_line: false,
        }];
        while let Some(step) = pending.pop() {
            match step {
                Step::Text(text) => escape(out, text, false),
                Step::Open {
                    element,
                    depth,
                    fresh_line,
                } => {
                    if fresh_line {
                        out.push_str(self.line_break);
                    }
                    let column = depth.unwrap_or(0);
                    pad(out, column);
                    out.push('<');
                    out.push_str(&element.tag);
                    let hang = depth.map(|_| column + element.tag.chars().count() + 1);
                    self.pairs(element, hang, out);
                    if element.children.is_empty() {
                        out.push_str("/>");
                    } else {
                        out.push('>');
                        schedule(element, depth, &mut pending);
                    }
                }
                Step::Close {
                    element,
                    depth,
                    text_last,
                } => {
                    if let (Some(column), false) = (depth, text_last) {
                        out.push_str(self.line_break);
                        pad(out, column);
                    }
                    out.push_str("</");
                    out.push_str(&element.tag);
                    out.push('>');
                }
            }
        }
    }

    /// Writes the ` name="value"` pairs. With a `hang` column, a pair goes to a new line once
    /// the pairs already on the current line take more bytes than the wrap width.
    fn pairs(&self, element: &XmlTag, hang: Option<usize>, out: &mut String) {
        let mut line_bytes: i64 = 0;
        for (name, value) in &element.attributes {
            if let Some(column) = hang.filter(|_| line_bytes > self.wrap) {
                out.push_str(self.line_break);
                pad(out, column);
                line_bytes = 0;
            }
            let start = out.len();
            out.push(' ');
            out.push_str(name);
            out.push_str("=\"");
            escape(out, value, true);
            out.push('"');
            let written = i64::try_from(out.len() - start).unwrap_or(i64::MAX);
            line_bytes = line_bytes.saturating_add(written);
        }
    }
}

/// Queues the children of `element` and its end tag, last first, as `pending` is a stack.
fn schedule<'t>(element: &'t XmlTag, depth: Option<usize>, pending: &mut Vec<Step<'t>>) {
    let is_text = |node: &XmlChild| matches!(node, XmlChild::Text(_));
    let children = &element.children;
    pending.push(Step::Close {
        element,
        depth,
        text_last: children.last().is_some_and(is_text),
    });
    for (index, child) in children.iter().enumerate().rev() {
        pending.push(match child {
            XmlChild::Text(text) => Step::Text(text),
            XmlChild::Tag(inner) if index > 0 && is_text(&children[index - 1]) => Step::Open {
                element: inner,
                depth: Some(0),
                fresh_line: false,
            },
            XmlChild::Tag(inner) => Step::Open {
                element: inner,
                depth: depth.map(|column| column + 2),
                fresh_line: depth.is_some(),
            },
        });
    }
}

fn pad(out: &mut String, spaces: usize) {
    out.extend(core::iter::repeat_n(' ', spaces));
}

/// Copies `text`, replacing each character that is not kept literal by an entity or a decimal
/// character reference (XML 1.0 section 4.1). Line feeds and carriage returns stay literal in
/// text; in attribute values they become references, so that attribute value normalisation
/// (XML 1.0 section 3.3.3) on reading keeps them.
fn escape(out: &mut String, text: &str, in_attribute: bool) {
    let mut run_start = 0;
    for (at, c) in text.char_indices() {
        if kept_literal(c) || (!in_attribute && matches!(c, '\n' | '\r')) {
            continue;
        }
        out.push_str(&text[run_start..at]);
        run_start = at + c.len_utf8();
        match c {
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            other => {
                let _ = write!(out, "&#{};", u32::from(other));
            }
        }
    }
    out.push_str(&text[run_start..]);
}
