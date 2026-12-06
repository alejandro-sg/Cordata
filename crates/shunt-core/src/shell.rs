//! Split a shell command into the segments a hook can judge, without running it.

/// Segments of a compound command. Quotes hide `&&`, `||`, `|`, `;`, and newlines.
pub fn segments(command: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = command.chars().peekable();
    let mut quote: Option<char> = None;
    while let Some(c) = chars.next() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => cur.push(c),
            None if c == '\'' || c == '"' => quote = Some(c),
            None if c == '&' && chars.peek() == Some(&'&') => {
                chars.next();
                push(&mut out, &mut cur);
            }
            None if c == '|' && chars.peek() == Some(&'|') => {
                chars.next();
                push(&mut out, &mut cur);
            }
            None if c == '|' || c == ';' || c == '\n' || c == '&' => push(&mut out, &mut cur),
            None => cur.push(c),
        }
    }
    push(&mut out, &mut cur);
    out
}

fn push(out: &mut Vec<String>, cur: &mut String) {
    let segment = cur.trim().to_owned();
    cur.clear();
    if !segment.is_empty() {
        out.push(segment);
    }
}

/// The command name, skipping leading `NAME=value` assignments.
pub fn argv0(segment: &str) -> Option<&str> {
    segment
        .split_whitespace()
        .find(|token| !token.contains('='))
}

pub fn tokens(segment: &str) -> Vec<&str> {
    segment.split_whitespace().collect()
}
