//! Passage splitting: break a block body into indexable text spans.
//!
//! Each passage is a contiguous range of the block body, split at paragraph breaks (`\n\n`) and
//! heading boundaries, sized to ~200–500 tokens (approximated as whitespace-delimited words).
//! Short adjacent passages are merged to avoid degenerate single-sentence vectors; a passage that
//! exceeds the ceiling is kept whole rather than mid-sentence split.

/// A contiguous text span within a block body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Passage {
    /// Byte offset of the first character in the source body.
    pub byte_start: usize,
    /// Byte offset one past the last character (exclusive).
    pub byte_end: usize,
    /// The passage text (a slice of the original body, owned for convenience).
    pub text: String,
}

const MIN_WORDS: usize = 40;
const TARGET_WORDS: usize = 200;
const MAX_WORDS: usize = 500;

fn word_count(s: &str) -> usize {
    s.split_whitespace().count()
}

/// Returns true if `line` is a Markdown heading (ATX style: `# …`, `## …`, etc.).
fn is_heading(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with('#') && trimmed[1..].starts_with([' ', '#'])
}

/// Split a block body into passages at paragraph breaks and heading boundaries.
///
/// The algorithm:
/// 1. Split the body into *raw segments* at `\n\n` boundaries and before heading lines.
/// 2. Greedily merge consecutive segments until adding the next would exceed `TARGET_WORDS`,
///    unless the current accumulator is below `MIN_WORDS` (in which case keep merging up to
///    `MAX_WORDS`).
/// 3. Each merged group becomes one `Passage`.
///
/// A block whose entire body is below `MIN_WORDS` returns a single passage (the whole body).
/// Empty bodies return an empty vec.
pub fn split_passages(body: &str) -> Vec<Passage> {
    if body.trim().is_empty() {
        return Vec::new();
    }

    let segments = split_raw_segments(body);
    if segments.is_empty() {
        return Vec::new();
    }

    merge_segments(body, &segments)
}

/// A raw segment: a contiguous region between paragraph breaks / heading boundaries.
struct RawSegment {
    byte_start: usize,
    byte_end: usize,
}

/// Split body into raw segments at `\n\n` and heading boundaries.
///
/// Walks line by line, tracking whether we've crossed a blank line since the last content line.
/// A blank-line gap or a heading starts a new segment.
fn split_raw_segments(body: &str) -> Vec<RawSegment> {
    let mut segments = Vec::new();
    let mut seg_start: Option<usize> = None;
    let mut saw_blank = false;

    let bytes = body.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len {
        let line_start = i;
        let line_end = bytes[i..]
            .iter()
            .position(|&b| b == b'\n')
            .map(|pos| i + pos)
            .unwrap_or(len);

        let line = &body[line_start..line_end];
        i = line_end + 1;

        if line.trim().is_empty() {
            saw_blank = true;
            continue;
        }

        let needs_break = is_heading(line) || (saw_blank && seg_start.is_some());

        if needs_break {
            if let Some(start) = seg_start.take() {
                let end = body[start..line_start].trim_end().len() + start;
                if end > start {
                    segments.push(RawSegment {
                        byte_start: start,
                        byte_end: end,
                    });
                }
            }
        }

        if seg_start.is_none() {
            seg_start = Some(line_start);
        }
        saw_blank = false;
    }

    if let Some(start) = seg_start {
        let end = body[start..].trim_end().len() + start;
        if end > start {
            segments.push(RawSegment {
                byte_start: start,
                byte_end: end,
            });
        }
    }

    segments
}

/// Merge raw segments greedily into passages of ~TARGET_WORDS.
fn merge_segments(body: &str, segments: &[RawSegment]) -> Vec<Passage> {
    let mut passages = Vec::new();
    let mut acc_start: usize = segments[0].byte_start;
    let mut acc_end: usize = segments[0].byte_end;
    let mut acc_words: usize = word_count(&body[acc_start..acc_end]);

    for seg in &segments[1..] {
        let seg_words = word_count(&body[seg.byte_start..seg.byte_end]);

        // If merging would stay under target, or current accumulator is too small, merge.
        if acc_words + seg_words <= TARGET_WORDS || acc_words < MIN_WORDS {
            if acc_words + seg_words > MAX_WORDS && acc_words >= MIN_WORDS {
                // Would exceed max and we're already big enough — flush first
                let text = body[acc_start..acc_end].trim().to_string();
                if !text.is_empty() {
                    passages.push(Passage {
                        byte_start: acc_start,
                        byte_end: acc_end,
                        text,
                    });
                }
                acc_start = seg.byte_start;
                acc_end = seg.byte_end;
                acc_words = seg_words;
            } else {
                acc_end = seg.byte_end;
                acc_words += seg_words;
            }
        } else {
            // Flush current accumulator and start new
            let text = body[acc_start..acc_end].trim().to_string();
            if !text.is_empty() {
                passages.push(Passage {
                    byte_start: acc_start,
                    byte_end: acc_end,
                    text,
                });
            }
            acc_start = seg.byte_start;
            acc_end = seg.byte_end;
            acc_words = seg_words;
        }
    }

    // Flush remaining
    let text = body[acc_start..acc_end].trim().to_string();
    if !text.is_empty() {
        passages.push(Passage {
            byte_start: acc_start,
            byte_end: acc_end,
            text,
        });
    }

    passages
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_body() {
        assert!(split_passages("").is_empty());
        assert!(split_passages("   \n\n  ").is_empty());
    }

    #[test]
    fn single_short_paragraph() {
        let body = "This is a short paragraph.";
        let passages = split_passages(body);
        assert_eq!(passages.len(), 1);
        assert_eq!(passages[0].text, "This is a short paragraph.");
        assert_eq!(passages[0].byte_start, 0);
        assert_eq!(passages[0].byte_end, body.len());
    }

    #[test]
    fn heading_splits() {
        let body =
            "## Introduction\n\nSome intro text here.\n\n## Details\n\nSome detail text here.";
        let passages = split_passages(body);
        // Short paragraphs get merged, but headings force boundaries.
        // Both sections are under MIN_WORDS so they may merge into one.
        // With these tiny texts, they'll merge into a single passage.
        assert!(!passages.is_empty());
        // Verify full content is covered
        let total_text: String = passages
            .iter()
            .map(|p| p.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(total_text.contains("Introduction"));
        assert!(total_text.contains("Details"));
    }

    #[test]
    fn paragraph_break_splits() {
        // Create two paragraphs each with enough words to stand alone
        let para1 = (0..50)
            .map(|i| format!("word{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        let para2 = (50..100)
            .map(|i| format!("word{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        let body = format!("{para1}\n\n{para2}");
        let passages = split_passages(&body);
        // Each paragraph has 50 words, which exceeds MIN_WORDS (40) but is under TARGET_WORDS (200),
        // so they get merged into one passage.
        assert_eq!(passages.len(), 1);
    }

    #[test]
    fn large_paragraphs_split() {
        // Create paragraphs that exceed TARGET_WORDS
        let para1 = (0..250)
            .map(|i| format!("word{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        let para2 = (250..500)
            .map(|i| format!("word{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        let body = format!("{para1}\n\n{para2}");
        let passages = split_passages(&body);
        assert_eq!(passages.len(), 2);
        assert!(passages[0].text.contains("word0"));
        assert!(passages[1].text.contains("word250"));
    }

    #[test]
    fn byte_offsets_are_correct() {
        let body = "First paragraph.\n\nSecond paragraph.";
        let passages = split_passages(body);
        for p in &passages {
            // The text should be extractable from the body using the byte offsets
            let extracted = body[p.byte_start..p.byte_end].trim();
            assert_eq!(extracted, p.text);
        }
    }

    #[test]
    fn heading_then_content() {
        let words = (0..250)
            .map(|i| format!("w{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        let body = format!("## Section One\n\n{words}\n\n## Section Two\n\n{words}");
        let passages = split_passages(&body);
        assert!(passages.len() >= 2);
        assert!(passages[0].text.starts_with("## Section One"));
        // The second passage should start with the second heading
        let second_heading_idx = passages.iter().position(|p| p.text.contains("Section Two"));
        assert!(second_heading_idx.is_some());
    }

    #[test]
    fn no_panic_on_unicode() {
        let body = "## Ünïcödé héading\n\nParagraph with émojis 🎉 and spëcial chars: café résumé.\n\nAnother paragraph.";
        let passages = split_passages(body);
        assert!(!passages.is_empty());
        for p in &passages {
            assert_eq!(body[p.byte_start..p.byte_end].trim(), p.text);
        }
    }
}
