//! Split a shell command into the segments a hook can judge, without running it.
//!
//! Handles single and double quotes (a backslash escapes inside double quotes and outside quotes), the separators
//! `&&`, `||`, `;`, `&` and newlines, pipes (`|`, `|&`), and redirections. It does not expand anything: `$(…)` and
//! backticks stay inside the word they appear in.

/// One simple command of a compound command line.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Segment {
    /// The words, quotes removed, redirections taken out.
    pub words: Vec<String>,
    /// Its standard output goes to the next command (`|`), not to the caller.
    pub piped: bool,
    /// Its standard output goes to a file (`>`, `>>`, `1>`, `&>`), not to the caller.
    pub redirected: bool,
    /// Files read on standard input (`< file`).
    pub inputs: Vec<String>,
}

impl Segment {
    /// The command name, skipping leading `NAME=value` assignments.
    pub fn argv0(&self) -> Option<&str> {
        self.words.iter().map(String::as_str).find(|w| !is_assignment(w))
    }

    /// The words after the command name.
    pub fn args(&self) -> &[String] {
        let at = self.words.iter().position(|w| !is_assignment(w)).map_or(self.words.len(), |i| i + 1);
        &self.words[at..]
    }

    /// Whether what it prints reaches the caller.
    pub fn prints(&self) -> bool {
        !self.piped && !self.redirected
    }
}

fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') && !name.starts_with(|c: char| c.is_ascii_digit())
    })
}

#[derive(Clone, Copy, PartialEq)]
enum Pending {
    None,
    /// The next word is where standard output goes.
    Stdout,
    /// The next word is where standard error goes (or another descriptor): dropped.
    Other,
    /// The next word is read on standard input.
    Input,
}

/// Parse a command line into segments.
pub fn parse(command: &str) -> Vec<Segment> {
    let mut out = Vec::new();
    let mut seg = Segment::default();
    let mut word = String::new();
    let mut in_word = false;
    let mut pending = Pending::None;
    let mut chars = command.chars().peekable();

    let finish_word = |seg: &mut Segment, word: &mut String, in_word: &mut bool, pending: &mut Pending| {
        if !*in_word {
            return;
        }
        let w = std::mem::take(word);
        *in_word = false;
        match std::mem::replace(pending, Pending::None) {
            Pending::None => seg.words.push(w),
            Pending::Stdout => seg.redirected = true,
            Pending::Other => {}
            Pending::Input => seg.inputs.push(w),
        }
    };
    let finish_seg = |out: &mut Vec<Segment>, seg: &mut Segment, piped: bool| {
        let mut done = std::mem::take(seg);
        done.piped = piped;
        if !done.words.is_empty() || !done.inputs.is_empty() {
            out.push(done);
        }
    };

    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                in_word = true;
                for q in chars.by_ref() {
                    if q == '\'' {
                        break;
                    }
                    word.push(q);
                }
            }
            '"' => {
                in_word = true;
                while let Some(q) = chars.next() {
                    match q {
                        '"' => break,
                        '\\' => {
                            if let Some(n) = chars.next() {
                                word.push(n);
                            }
                        }
                        _ => word.push(q),
                    }
                }
            }
            '\\' => {
                if let Some(n) = chars.next() {
                    if n != '\n' {
                        in_word = true;
                        word.push(n);
                    }
                }
            }
            ' ' | '\t' => finish_word(&mut seg, &mut word, &mut in_word, &mut pending),
            '\n' | ';' => {
                finish_word(&mut seg, &mut word, &mut in_word, &mut pending);
                finish_seg(&mut out, &mut seg, false);
            }
            '&' => {
                finish_word(&mut seg, &mut word, &mut in_word, &mut pending);
                match chars.peek() {
                    Some('&') => {
                        chars.next();
                        finish_seg(&mut out, &mut seg, false);
                    }
                    Some('>') => {
                        // `&>` and `&>>`: both streams to a file.
                        chars.next();
                        if chars.peek() == Some(&'>') {
                            chars.next();
                        }
                        pending = Pending::Stdout;
                    }
                    _ => finish_seg(&mut out, &mut seg, false),
                }
            }
            '|' => {
                finish_word(&mut seg, &mut word, &mut in_word, &mut pending);
                match chars.peek() {
                    Some('|') => {
                        chars.next();
                        finish_seg(&mut out, &mut seg, false);
                    }
                    Some('&') => {
                        chars.next();
                        finish_seg(&mut out, &mut seg, true);
                    }
                    _ => finish_seg(&mut out, &mut seg, true),
                }
            }
            '>' | '<' => {
                // A descriptor number written right before it (`2>`, `1>`) belongs to the operator, not a word.
                let fd: Option<u32> = if in_word && !word.is_empty() && word.chars().all(|d| d.is_ascii_digit()) {
                    let n = word.parse().ok();
                    word.clear();
                    in_word = false;
                    n
                } else {
                    finish_word(&mut seg, &mut word, &mut in_word, &mut pending);
                    None
                };
                if c == '<' {
                    // `<<` (here-doc) and `<<<` (here-string) read no file.
                    if chars.peek() == Some(&'<') {
                        while chars.peek() == Some(&'<') {
                            chars.next();
                        }
                        pending = Pending::Other;
                    } else {
                        pending = Pending::Input;
                    }
                    continue;
                }
                if chars.peek() == Some(&'>') {
                    chars.next();
                }
                if chars.peek() == Some(&'&') {
                    // `2>&1`, `>&2`: a descriptor duplicate. `2>&1` keeps stderr in what the caller sees.
                    chars.next();
                    let mut target = String::new();
                    while let Some(d) = chars.peek().copied().filter(|d| d.is_ascii_digit() || *d == '-') {
                        target.push(d);
                        chars.next();
                    }
                    if fd.unwrap_or(1) == 1 && target != "1" {
                        seg.redirected = true;
                    }
                    continue;
                }
                pending = if fd.unwrap_or(1) == 1 { Pending::Stdout } else { Pending::Other };
            }
            _ => {
                in_word = true;
                word.push(c);
            }
        }
    }
    finish_word(&mut seg, &mut word, &mut in_word, &mut pending);
    finish_seg(&mut out, &mut seg, false);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(cmd: &str) -> Vec<Vec<String>> {
        parse(cmd).into_iter().map(|s| s.words).collect()
    }

    #[test]
    fn quotes_hide_separators_and_keep_spaces() {
        assert_eq!(words(r#"echo "a && cat .env""#), vec![vec!["echo".to_owned(), "a && cat .env".to_owned()]]);
        assert_eq!(words("cat 'my file.rs'"), vec![vec!["cat".to_owned(), "my file.rs".to_owned()]]);
        assert_eq!(words(r"cat my\ file.rs"), vec![vec!["cat".to_owned(), "my file.rs".to_owned()]]);
        assert_eq!(words("a && b || c; d & e").len(), 5);
    }

    #[test]
    fn pipes_and_redirects_mark_where_output_goes() {
        let s = parse("cat big | grep x");
        assert!(s[0].piped && !s[0].prints());
        assert!(s[1].prints());
        assert!(parse("cat big > out.txt")[0].redirected);
        assert!(parse("cat big >>out.txt")[0].redirected);
        assert!(parse("cat big &> out.txt")[0].redirected);
        assert!(parse("cat big 2>/dev/null")[0].prints(), "only stderr went away");
        assert!(parse("cat big 2>&1")[0].prints());
        assert_eq!(parse("cat big 2>/dev/null")[0].words, ["cat", "big"]);
        let input = parse("wc -l < big.txt");
        assert_eq!(input[0].inputs, ["big.txt"]);
        assert_eq!(input[0].words, ["wc", "-l"]);
        assert!(parse("cat <<EOF")[0].inputs.is_empty());
    }

    #[test]
    fn assignments_are_not_the_command() {
        let s = &parse("LC_ALL=C cat file")[0];
        assert_eq!(s.argv0(), Some("cat"));
        assert_eq!(s.args(), ["file"]);
    }
}
