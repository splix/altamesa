//! Re-indenting XML held in a cell.
//!
//! The counterpart of [`crate::json_format`] for the other format a text
//! column arrives in minified: one long line of markup, written by whatever
//! produced the file rather than for anyone to read.

use quick_xml::events::Event;
use quick_xml::{Reader, Writer};

/// Indentation of a laid-out document. Two spaces, as the JSON view uses, so
/// the two tabs read alike.
const INDENT: usize = 2;

/// The value laid out as XML, or None when it is not XML.
///
/// The declaration is what counts as XML here. A lone `<tag>` opens plenty of
/// things that are not documents — an HTML fragment, a log line about a
/// generic — and a view that mangles one of those is worse than no view.
///
/// The old layout is replaced by a new one, and nothing else is: see
/// [`is_layout`] for which whitespace counts as layout, since XML alone
/// cannot say.
pub fn pretty(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if !trimmed.starts_with("<?xml") {
        return None;
    }

    let events = read_document(trimmed)?;
    write_indented(&events)
}

/// Every event of the document, or None where it is not one whole document.
///
/// The reader is strict about tags that do not match, and silent about a
/// document that simply stops — so what it read has to be counted: a value cut
/// in half on its way into the column leaves elements open, and text or a
/// second root outside the first is a sign the value is something else that
/// happens to start with a declaration.
fn read_document(document: &str) -> Option<Vec<Event<'_>>> {
    let mut reader = Reader::from_str(document);
    let mut events = Vec::new();
    let mut depth = 0usize;
    let mut roots = 0usize;

    loop {
        let event = match reader.read_event() {
            Ok(Event::Eof) => break,
            Ok(event) => event,
            Err(_) => return None,
        };
        match &event {
            Event::Start(_) => {
                roots += usize::from(depth == 0);
                depth += 1;
            }
            Event::Empty(_) => roots += usize::from(depth == 0),
            Event::End(_) => depth = depth.checked_sub(1)?,
            Event::Text(text) if depth == 0 && !is_blank(text) => return None,
            _ => {}
        }
        events.push(event);
    }

    (depth == 0 && roots == 1).then_some(events)
}

/// The document written out again, indented by depth and with the layout it
/// arrived in left behind.
fn write_indented(events: &[Event<'_>]) -> Option<String> {
    let mut writer = Writer::new_with_indent(Vec::new(), b' ', INDENT);

    for event in events {
        if matches!(event, Event::Text(text) if is_layout(text)) {
            continue;
        }
        writer.write_event(event.borrow()).ok()?;
    }

    String::from_utf8(writer.into_inner()).ok()
}

/// Whether a run of text is the layout the document arrived in, rather than
/// something the document says. The one judgement call here, because XML
/// gives a document no way to state which of its whitespace matters.
///
/// A line break is the tell. Whitespace holding one is how a document was
/// spread over lines, and the writer is about to spread it over lines again.
/// Whitespace without one sits between things on a line — the space in
/// `<p><b>a</b> <i>b</i></p>` is the gap between two words, and dropping it
/// would run them together. Trimming every text event instead, which is what
/// the reader offers, loses both kinds.
fn is_layout(text: &[u8]) -> bool {
    text.contains(&b'\n') && text.iter().all(u8::is_ascii_whitespace)
}

fn is_blank(text: &[u8]) -> bool {
    text.iter().all(u8::is_ascii_whitespace)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_a_document_on_one_line_gets_laid_out() {
        let pretty =
            pretty(r#"<?xml version="1.0"?><root><item id="1">first</item></root>"#).unwrap();

        assert_eq!(
            pretty,
            "<?xml version=\"1.0\"?>\n<root>\n  <item id=\"1\">first</item>\n</root>"
        );
    }

    #[test]
    fn test_nesting_earns_a_level_of_indent() {
        let pretty = pretty(r#"<?xml version="1.0"?><a><b><c>deep</c></b></a>"#).unwrap();

        let indents: Vec<usize> = pretty
            .lines()
            .map(|line| line.len() - line.trim_start().len())
            .collect();
        assert_eq!(indents, [0, 0, 2, 4, 2, 0]);
    }

    #[test]
    fn test_escapes_and_empty_elements_survive() {
        // A rendering that unescaped an entity would be showing markup the
        // value does not contain
        let pretty = pretty(r#"<?xml version="1.0"?><r><a>x &amp; y</a><b/></r>"#).unwrap();

        assert!(pretty.contains("x &amp; y"), "{}", pretty);
        assert!(pretty.contains("<b/>"), "{}", pretty);
    }

    #[test]
    fn test_words_around_a_child_element_keep_their_spaces() {
        // The layout is dropped between elements and kept inside a text run:
        // trimming both — which is what the reader offers — would run the
        // words together and change what the document says
        let pretty = pretty(r#"<?xml version="1.0"?><p>Hello <b>you</b> and <i>them</i></p>"#)
            .unwrap();

        assert!(pretty.contains("<p>Hello <b>you</b> and <i>them</i>"), "{}", pretty);
    }

    #[test]
    fn test_a_space_between_two_elements_is_kept() {
        // Nothing but elements around it, and it is still the gap between two
        // words — which is why the line break, not the surroundings, is what
        // tells layout from content
        let pretty = pretty(r#"<?xml version="1.0"?><p><b>a</b> <i>b</i></p>"#).unwrap();

        assert!(pretty.contains("<b>a</b> <i>b</i>"), "{}", pretty);
    }

    #[test]
    fn test_an_element_holding_one_space_still_holds_it() {
        // A delimiter or a padding field, which an empty element is not
        let pretty = pretty(r#"<?xml version="1.0"?><sep> </sep>"#).unwrap();

        assert!(pretty.ends_with("<sep> </sep>"), "{}", pretty);
    }

    #[test]
    fn test_a_declaration_alone_is_not_a_document() {
        // Nothing to lay out, and a selector offering a choice between two
        // identical panes
        assert_eq!(pretty(r#"<?xml version="1.0"?>"#), None);
        assert_eq!(pretty(r#"<?xml version="1.0"?>   "#), None);
    }

    #[test]
    fn test_anything_past_the_root_element_is_not_a_document() {
        // A value that opens with a declaration and goes on to be something
        // else is not one the window should be re-indenting
        assert_eq!(pretty(r#"<?xml version="1.0"?><r></r>trailing"#), None);
        assert_eq!(pretty(r#"<?xml version="1.0"?><a/><b/>"#), None);
    }

    #[test]
    fn test_a_document_that_is_already_laid_out_stays_that_way() {
        let source = "<?xml version=\"1.0\"?>\n<root>\n  <a>text</a>\n</root>";

        assert_eq!(pretty(source).unwrap(), source);
    }

    #[test]
    fn test_text_that_is_not_xml_is_left_alone() {
        assert_eq!(pretty("just a value"), None);
        assert_eq!(pretty(r#"{"id":1}"#), None);
        assert_eq!(pretty(""), None);
    }

    #[test]
    fn test_markup_without_a_declaration_is_not_claimed() {
        // Vec<T> in a log line opens the same way a document does
        assert_eq!(pretty("<root><item>first</item></root>"), None);
        assert_eq!(pretty("expected <String> but found <i32>"), None);
    }

    #[test]
    fn test_xml_that_does_not_parse_is_not_offered() {
        // The end tag names a different element
        assert_eq!(pretty(r#"<?xml version="1.0"?><a>text</b>"#), None);
        // Cut off mid-document, the way a truncated value arrives
        assert_eq!(pretty(r#"<?xml version="1.0"?><a><b>text"#), None);
    }

    #[test]
    fn test_surrounding_whitespace_does_not_hide_the_document() {
        assert!(pretty("\n  <?xml version=\"1.0\"?><a>text</a>\n").is_some());
    }
}
