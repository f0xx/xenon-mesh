//! UTF-8-safe string slices.
//!
//! Raw `text[start..end]` panics when an index falls inside a multi-byte
//! character. These helpers return an empty slice instead.

pub fn from(text: &str, start: usize) -> &str {
    text.get(start..).unwrap_or("")
}

pub fn until(text: &str, end: usize) -> &str {
    text.get(..end).unwrap_or("")
}

pub fn between(text: &str, start: usize, end: usize) -> &str {
    text.get(start..end).unwrap_or("")
}

pub fn drain_until(text: &mut String, end: usize) {
    if text.get(..end).is_some() {
        text.drain(..end);
    }
}
