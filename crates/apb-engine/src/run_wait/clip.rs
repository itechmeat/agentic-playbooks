//! The tail of a long text, as the run surfaces keep it: a leaf, so a view
//! that clips (the repair object of a failed run) needs nothing else of
//! [`super`].

/// Keeps at most `max` bytes of `text`, preferring the tail (a failed
/// process usually prints its error last) and cutting on a char boundary.
/// Returns the kept text and whether anything was dropped.
pub fn clip_tail(text: &str, max: usize) -> (String, bool) {
    if text.len() <= max {
        return (text.to_string(), false);
    }
    let mut start = text.len() - max;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    (
        format!(
            "[... {} earlier bytes omitted ...]\n{}",
            start,
            &text[start..]
        ),
        true,
    )
}
