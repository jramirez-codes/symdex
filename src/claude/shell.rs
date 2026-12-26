//! Just enough shell parsing to see which programs a Bash command runs on which files. It is a
//! heuristic, not a shell: expansions are left as they are.

/// One simple command of a command line.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Segment {
    /// The program and its arguments, unquoted, without redirections and leading `VAR=value`s.
    pub words: Vec<String>,
    /// Whether its input comes from a pipe.
    pub piped: bool,
}

/// What the word being read is for.
#[derive(Clone, Copy, PartialEq)]
enum Role {
    Argument,
    RedirectTarget,
    HeredocEnd,
}

struct Parser {
    segments: Vec<Segment>,
    current: Segment,
    word: Option<String>,
    role: Role,
    /// The end markers of the here-documents that start on the next line.
    heredocs: Vec<String>,
}

impl Parser {
    fn push(&mut self, c: char) {
        self.word.get_or_insert_default().push(c);
    }

    fn end_word(&mut self) {
        let Some(word) = self.word.take() else { return };
        match std::mem::replace(&mut self.role, Role::Argument) {
            Role::Argument if self.current.words.is_empty() && is_assignment(&word) => {}
            Role::Argument => self.current.words.push(word),
            Role::RedirectTarget => {}
            Role::HeredocEnd => self.heredocs.push(word),
        }
    }

    /// End the command; `piped` says whether the next one reads its output.
    fn end_segment(&mut self, piped: bool) {
        self.end_word();
        self.role = Role::Argument;
        let done = std::mem::replace(&mut self.current, Segment { words: Vec::new(), piped });
        if !done.words.is_empty() {
            self.segments.push(done);
        }
    }
}

/// `NAME=value`, as before a command.
fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
}

/// The simple commands in `command`, in order.
pub fn segments(command: &str) -> Vec<Segment> {
    let chars: Vec<char> = command.chars().collect();
    let at = |i: usize| chars.get(i).copied();
    let mut p = Parser { segments: Vec::new(), current: Segment::default(), word: None, role: Role::Argument, heredocs: Vec::new() };
    let mut i = 0;
    while let Some(c) = at(i) {
        i += 1;
        match c {
            '\'' | '"' => {
                p.word.get_or_insert_default();
                while let Some(q) = at(i) {
                    i += 1;
                    if q == c {
                        break;
                    }
                    if c == '"' && q == '\\' && matches!(at(i), Some('"' | '\\' | '$' | '`')) {
                        p.push(chars[i]);
                        i += 1;
                    } else {
                        p.push(q);
                    }
                }
            }
            '\\' => {
                if let Some(next) = at(i) {
                    i += 1;
                    if next != '\n' {
                        p.push(next);
                    }
                }
            }
            '#' if p.word.is_none() => {
                while at(i).is_some_and(|c| c != '\n') {
                    i += 1;
                }
            }
            '\n' => {
                p.end_segment(false);
                for end in std::mem::take(&mut p.heredocs) {
                    i = after_heredoc(&chars, i, &end);
                }
            }
            '&' if at(i) == Some('>') => p.end_word(),
            '|' if at(i) == Some('|') => {
                i += 1;
                p.end_segment(false);
            }
            '|' => {
                i += usize::from(at(i) == Some('&'));
                p.end_segment(true);
            }
            ';' | '&' | '(' | ')' => p.end_segment(false),
            '<' if at(i) == Some('<') && at(i + 1) != Some('<') => {
                p.end_word();
                i += 1;
                i += usize::from(at(i) == Some('-'));
                p.role = Role::HeredocEnd;
            }
            '<' | '>' => {
                // The number in `2>` is a file descriptor, not an argument.
                if p.word.as_ref().is_some_and(|w| w.chars().all(|c| c.is_ascii_digit())) {
                    p.word = None;
                }
                p.end_word();
                while matches!(at(i), Some('<' | '>' | '&' | '|')) {
                    i += 1;
                }
                p.role = Role::RedirectTarget;
            }
            c if c.is_whitespace() => p.end_word(),
            c => p.push(c),
        }
    }
    p.end_segment(false);
    p.segments
}

/// The position after the here-document that starts at `i` and ends with the line `end`.
fn after_heredoc(chars: &[char], mut i: usize, end: &str) -> usize {
    while i < chars.len() {
        let len = chars[i..].iter().position(|&c| c == '\n').unwrap_or(chars.len() - i);
        let line: String = chars[i..i + len].iter().collect();
        i = (i + len + 1).min(chars.len());
        if line.trim() == end {
            break;
        }
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each command's words joined by spaces, `|` before the piped ones.
    fn parsed(command: &str) -> Vec<String> {
        segments(command).into_iter().map(|s| format!("{}{}", if s.piped { "|" } else { "" }, s.words.join(" "))).collect()
    }

    #[test]
    fn commands_are_split_at_operators() {
        assert_eq!(parsed("cd a && cat b.rs | head; ls || true\npwd & id"), ["cd a", "cat b.rs", "|head", "ls", "true", "pwd", "id"]);
        assert_eq!(parsed("echo $(cat a.rs)"), ["echo $", "cat a.rs"]);
    }

    #[test]
    fn quotes_escapes_and_comments() {
        assert_eq!(segments(r#"grep "a|b; \"c" 'x y'.rs a\ b"#)[0].words, ["grep", "a|b; \"c", "x y.rs", "a b"]);
        assert_eq!(parsed("ls # cat a.rs\nid"), ["ls", "id"]);
        assert_eq!(parsed("cat \\\n a.rs"), ["cat a.rs"]);
        assert_eq!(parsed("cat 'unclosed"), ["cat unclosed"]);
    }

    #[test]
    fn assignments_and_redirections_are_dropped() {
        assert_eq!(parsed("A=1 B=2 cat x=1 a.rs 2>&1 >out.rs 2>/dev/null"), ["cat x=1 a.rs"]);
        assert_eq!(parsed("cargo test &> log.rs; cat <in.rs"), ["cargo test", "cat"]);
        assert_eq!(parsed("cat <<< text; id"), ["cat", "id"]);
    }

    #[test]
    fn heredoc_bodies_are_not_commands() {
        assert_eq!(parsed("cat > a.rs <<'EOF'\ncat b.rs\nEOF\nid"), ["cat", "id"]);
        assert_eq!(parsed("cat <<-END | wc\ncat b.rs\n\tEND\nid"), ["cat", "|wc", "id"]);
        assert_eq!(parsed("cat <<EOF\nnever closed"), ["cat"]);
    }
}
