//! Re-indenting JSON held in a cell.
//!
//! A column that carries JSON carries it minified — one line, no spaces —
//! which is how a machine writes it and not how anyone reads it. The detail
//! window offers the same value laid out, and this is where that happens.

use json_pretty_compact::PrettyCompactFormatter;
use serde::Serialize;
use serde_json::{Serializer, Value};

/// The value laid out as JSON, or None when it is not JSON to begin with.
///
/// The bracket check comes first because most cell values are not JSON at
/// all, and handing every string a parser reads to the end is a cost the
/// window would pay for nothing. It also settles what counts as JSON here: a
/// bare number or quoted string is a valid JSON document, and laying one out
/// would produce the value it already is.
///
/// The value goes through a parser, so what comes back is what the parser
/// made of it. Keys keep their order and numbers their digits, but a repeated
/// key does not survive — `{"id":1,"id":2}` lays out as `{ "id": 2 }`, which
/// is what every JSON reader would do with it and still not what the file
/// holds. Unformatted is where the value itself stays.
pub fn pretty(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if !trimmed.starts_with(['{', '[']) {
        return None;
    }

    let value: Value = serde_json::from_str(trimmed).ok()?;

    let mut out = Vec::new();
    let mut serializer = Serializer::with_formatter(&mut out, PrettyCompactFormatter::new());
    value.serialize(&mut serializer).ok()?;
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_an_object_gets_laid_out() {
        let pretty = pretty(r#"{"id":1,"tags":["a","b"]}"#).unwrap();

        assert_eq!(pretty, "{ \"id\": 1, \"tags\": [ \"a\", \"b\" ] }");
    }

    #[test]
    fn test_a_long_object_breaks_into_lines() {
        let value = format!(r#"{{"note":"{}","id":1}}"#, "x".repeat(200));

        let pretty = pretty(&value).unwrap();

        assert!(pretty.lines().count() > 1, "{}", pretty);
        assert!(pretty.contains("\"id\": 1"));
    }

    #[test]
    fn test_keys_keep_the_order_the_value_had() {
        // Sorting them would be the viewer editing the value it was asked to
        // show: what the file holds is what the window shows
        let pretty = pretty(r#"{"zeta":1,"alpha":2,"middle":3}"#).unwrap();

        let keys: Vec<&str> = pretty
            .match_indices('"')
            .step_by(2)
            .map(|(start, _)| &pretty[start + 1..])
            .filter_map(|rest| rest.split('"').next())
            .collect();
        assert_eq!(keys, ["zeta", "alpha", "middle"]);
    }

    #[test]
    fn test_numbers_keep_every_digit_they_arrived_with() {
        // Through f64 this one comes back as 3.141592653589793, and a viewer
        // that quietly rounds the data is worse than one that shows nothing
        let value = r#"{"pi":3.14159265358979311599796346854,"id":18446744073709551615}"#;

        let pretty = pretty(value).unwrap();

        assert!(pretty.contains("3.14159265358979311599796346854"), "{}", pretty);
        assert!(pretty.contains("18446744073709551615"), "{}", pretty);
    }

    #[test]
    fn test_a_repeated_key_does_not_survive_the_parser() {
        // Pinned because it is the one thing the laid-out view cannot show,
        // and the window opens on that view
        assert_eq!(pretty(r#"{"id":1,"id":2}"#).unwrap(), r#"{ "id": 2 }"#);
    }

    #[test]
    fn test_text_that_is_not_json_is_left_alone() {
        assert_eq!(pretty("just a value"), None);
        assert_eq!(pretty("42"), None);
        assert_eq!(pretty("\"a string\""), None);
        assert_eq!(pretty(""), None);
    }

    #[test]
    fn test_json_that_does_not_parse_is_not_offered() {
        // Half a value, the way a truncated log line arrives
        assert_eq!(pretty(r#"{"id":1,"tags":["a""#), None);
        // Opens like an object and is not one
        assert_eq!(pretty("{not json at all}"), None);
    }

    #[test]
    fn test_surrounding_whitespace_does_not_hide_the_json() {
        assert!(pretty("\n  {\"id\":1}\n").is_some());
    }
}
