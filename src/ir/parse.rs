//! Source text to a bracket-matched tree.
//!
//! This stage only understands syntax: it does not fuse runs or look at loops.
//! Non-command bytes are ignored, so programs may be freely annotated with
//! comments. Every node records the byte offset of the command that made it,
//! which `-g` uses to point at the running command.

use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseError {
    /// A `]` without a matching `[`.
    UnmatchedClose(usize),
    /// A `[` that is never closed.
    UnmatchedOpen(usize),
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ParseError::UnmatchedClose(pos) => {
                write!(f, "unmatched ']' at byte offset {pos}")
            }
            ParseError::UnmatchedOpen(pos) => {
                write!(f, "unmatched '[' at byte offset {pos} (never closed)")
            }
        }
    }
}

impl std::error::Error for ParseError {}

/// One node of the raw tree: a single command, or a loop body.
///
/// The second field is the byte offset of the command in the source (for a
/// loop, the offset of its `[`).
#[derive(Debug, Clone)]
pub(crate) enum Raw {
    Add(i64, u32),
    Move(i64, u32),
    Out(u32),
    In(u32),
    Loop(Vec<Raw>, u32),
}

/// Parse Brainfuck source into a tree of raw operations.
pub(crate) fn parse(src: &str) -> Result<Vec<Raw>, ParseError> {
    let mut stack: Vec<Vec<Raw>> = vec![Vec::new()];
    // Byte offsets of the opening brackets, for error reporting and for the
    // loops that own them.
    let mut opens: Vec<usize> = Vec::new();

    for (pos, byte) in src.bytes().enumerate() {
        let pos = pos as u32;
        let group = match byte {
            b'+' => Raw::Add(1, pos),
            b'-' => Raw::Add(-1, pos),
            b'>' => Raw::Move(1, pos),
            b'<' => Raw::Move(-1, pos),
            b'.' => Raw::Out(pos),
            b',' => Raw::In(pos),
            b'[' => {
                opens.push(pos as usize);
                stack.push(Vec::new());
                continue;
            }
            b']' => {
                let body = stack.pop().expect("parser always keeps a root group");
                let Some(open) = opens.pop() else {
                    return Err(ParseError::UnmatchedClose(pos as usize));
                };
                Raw::Loop(body, open as u32)
            }
            _ => continue,
        };
        stack
            .last_mut()
            .expect("parser always keeps a root group")
            .push(group);
    }

    if let Some(pos) = opens.pop() {
        return Err(ParseError::UnmatchedOpen(pos));
    }

    Ok(stack.pop().expect("parser always keeps a root group"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignores_comments() {
        let tree = parse("hello + world . junk").unwrap();
        assert!(matches!(tree[0], Raw::Add(1, _)));
        assert!(matches!(tree[1], Raw::Out(_)));
        assert_eq!(tree.len(), 2);
    }

    #[test]
    fn keeps_one_node_per_command() {
        assert_eq!(parse("+++").unwrap().len(), 3);
    }

    #[test]
    fn records_source_offsets() {
        let tree = parse("ab+cd>").unwrap();
        assert!(matches!(tree[0], Raw::Add(1, 2)));
        assert!(matches!(tree[1], Raw::Move(1, 5)));
    }

    #[test]
    fn a_loop_remembers_its_opening_bracket() {
        let tree = parse("+ [ - ]").unwrap();
        let Raw::Loop(body, src) = &tree[1] else {
            panic!("expected a loop");
        };
        assert_eq!(*src, 2);
        assert!(matches!(body[0], Raw::Add(-1, 4)));
    }

    #[test]
    fn nests_loop_bodies() {
        let tree = parse("[[]]").unwrap();
        let Raw::Loop(outer, _) = &tree[0] else {
            panic!("expected an outer loop");
        };
        assert!(matches!(outer[0], Raw::Loop(_, _)));
    }

    #[test]
    fn reports_bad_brackets() {
        assert_eq!(parse("[[]").unwrap_err(), ParseError::UnmatchedOpen(0));
        assert_eq!(parse("]").unwrap_err(), ParseError::UnmatchedClose(0));
        assert_eq!(parse("+[+] ]").unwrap_err(), ParseError::UnmatchedClose(5));
    }
}
