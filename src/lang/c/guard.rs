//! Whether a range of C or C++ is one declaration or definition, whole and alone: what has to be
//! known before the range is overwritten.
//!
//! The grammars recover from macros they can't read by taking a neighbour into a symbol's range, or
//! by ending the range early. This looks at the original text, and only at its brackets, `;`s and
//! `#if`s, so that it doesn't share the parser's mistakes. In doubt it says no.

use std::ops::Range;

use super::{Lexeme, Token, directive_line, is_annotation, is_export, is_macro, is_qualifier, is_tag_key, lex};

/// The most branches of one `#if` that are each read.
const MAX_READINGS: usize = 8;

const HEAD_OR_TAIL: &str = "its brackets don't balance, so part of it or of a neighbour is missing";
const BRANCHES: &str = "an #if, #else or #endif in it belongs to code outside it";
const SEVERAL: &str = "it holds more than one declaration or definition";

/// Why `range` of `src`, said to be all of the symbol `name`, may hold something else; `None` if it
/// is one item.
pub(super) fn doubt(src: &[u8], range: Range<usize>, name: &str, define: bool) -> Option<&'static str> {
    let all = lex(src);
    let first = all.partition_point(|t| t.end <= range.start);
    let count = all[first..].partition_point(|t| t.start < range.end);
    let tokens = &all[first..first + count];
    if define {
        // The line may go on with a comment, and in a CRLF file with the `\r`.
        let whole = matches!(tokens, [t] if t.what == Lexeme::Directive && t.start == range.start && ends_line(&src[range.end.min(t.end)..t.end]));
        return (!whole).then_some("it isn't one #define");
    }
    let cut = |t: &Token| t.start < range.start || t.end > range.end;
    let (Some(start), Some(end)) = (tokens.first(), tokens.last()) else { return Some("it holds no code") };
    if cut(start) || cut(end) {
        return Some("it starts or ends inside a comment, a string or a directive");
    }
    let tokens: Vec<Token> = tokens.iter().filter(|t| !matches!(t.what, Lexeme::LineComment | Lexeme::BlockComment)).copied().collect();
    let readings = match branches(src, &tokens) {
        Ok(most) => most.clamp(1, MAX_READINGS),
        Err(why) => return Some(why),
    };
    // `operator+=`, `~Foo`, `Foo<int>`: a word of it that the text must have.
    let word = name.split(|c: char| !(c.is_alphanumeric() || c == '_')).find(|word| !word.is_empty());
    let mut named = word.is_none();
    for reading in 0..readings {
        let kept = match read(src, &tokens, reading) {
            Ok(kept) => kept,
            Err(why) => return Some(why),
        };
        match Item::new(src, &kept).check(word) {
            Ok(found) => named |= found,
            Err(why) => return Some(why),
        }
    }
    (!named).then_some("its name isn't declared there")
}

/// Whether nothing but space and comments is in `rest`, the end of a directive.
fn ends_line(rest: &[u8]) -> bool {
    lex(rest).iter().all(|t| matches!(t.what, Lexeme::LineComment | Lexeme::BlockComment))
}

fn is_conditional(word: &[u8]) -> bool {
    matches!(word, b"if" | b"ifdef" | b"ifndef" | b"else" | b"elif" | b"elifdef" | b"elifndef" | b"endif")
}

/// How many branches the `#if` with the most has, counting the one that isn't written; an error
/// where an `#if` has only a part of its lines among `tokens`.
fn branches(src: &[u8], tokens: &[Token]) -> Result<usize, &'static str> {
    let (mut open, mut most) = (Vec::new(), 0);
    for token in tokens.iter().filter(|t| t.what == Lexeme::Directive) {
        match directive_line(src, *token).1 {
            b"if" | b"ifdef" | b"ifndef" => open.push(2),
            b"elif" | b"elifdef" | b"elifndef" => *open.last_mut().ok_or(BRANCHES)? += 1,
            b"else" if open.is_empty() => return Err(BRANCHES),
            b"endif" => most = most.max(open.pop().ok_or(BRANCHES)?),
            _ => {}
        }
    }
    if open.is_empty() { Ok(most) } else { Err(BRANCHES) }
}

/// The tokens left when every `#if` takes its branch `reading`, or its last where it has fewer;
/// one without an `#else` has an empty last branch. The conditional lines stay.
fn read(src: &[u8], tokens: &[Token], reading: usize) -> Result<Vec<Token>, &'static str> {
    struct If {
        /// Its branches' first lines, then its end.
        lines: Vec<usize>,
        has_else: bool,
    }
    let mut keep = vec![true; tokens.len()];
    let mut open: Vec<If> = Vec::new();
    for (at, token) in tokens.iter().enumerate().filter(|(_, t)| t.what == Lexeme::Directive) {
        let (line, word) = directive_line(src, *token);
        match word {
            b"if" | b"ifdef" | b"ifndef" => {
                // `#if 0`: no code, and perhaps no brackets that match.
                let never = word == b"if" && line[word.len()..].trim_ascii() == b"0";
                open.push(If { lines: vec![at], has_else: false });
                if never {
                    let end = skipped(src, tokens, at);
                    keep[at + 1..end].fill(false);
                }
            }
            b"else" | b"elif" | b"elifdef" | b"elifndef" => {
                let last = open.last_mut().ok_or(BRANCHES)?;
                last.lines.push(at);
                last.has_else |= word == b"else";
            }
            b"endif" => {
                let If { mut lines, has_else } = open.pop().ok_or(BRANCHES)?;
                lines.push(at);
                let written = lines.len() - 1;
                let taken = reading.min(if has_else { written - 1 } else { written });
                for (branch, ends) in lines.windows(2).enumerate().filter(|&(branch, _)| branch != taken) {
                    debug_assert!(branch < written);
                    keep[ends[0] + 1..ends[1]].fill(false);
                }
            }
            _ => {}
        }
    }
    Ok(tokens.iter().zip(keep).filter(|&(_, keep)| keep).map(|(token, _)| *token).collect())
}

/// Where the branch that starts at the directive `at` ends.
fn skipped(src: &[u8], tokens: &[Token], at: usize) -> usize {
    let mut depth = 0;
    for (i, token) in tokens.iter().enumerate().skip(at + 1).filter(|(_, t)| t.what == Lexeme::Directive) {
        match directive_line(src, *token).1 {
            b"if" | b"ifdef" | b"ifndef" => depth += 1,
            word if is_conditional(word) && depth == 0 => return i,
            b"endif" => depth -= 1,
            _ => {}
        }
    }
    tokens.len()
}

/// What a `}` outside all other brackets ends.
#[derive(Clone, Copy, PartialEq)]
enum Brace {
    /// A class or an enum: a variable's name may follow.
    Type,
    /// A value: an operator, a comma or the end follows.
    Value,
    /// A `requires` expression, after which the item goes on.
    Requires,
    /// A function's body or a namespace: the item is over.
    Body,
}

struct Item<'a> {
    src: &'a [u8],
    tokens: &'a [Token],
}

impl<'a> Item<'a> {
    fn new(src: &'a [u8], tokens: &'a [Token]) -> Self {
        Self { src, tokens }
    }

    fn text(&self, i: usize) -> &'a [u8] {
        self.tokens.get(i).map_or(b"", |t| &self.src[t.start..t.end])
    }

    fn is_word(&self, i: usize) -> bool {
        self.tokens.get(i).is_some_and(|t| t.what == Lexeme::Word)
    }

    /// The token after the `<...>` that opens at `open`.
    fn after_angles(&self, open: usize) -> Option<usize> {
        let (mut angles, mut others) = (0, 0);
        for at in open..self.tokens.len() {
            match self.text(at) {
                b"(" | b"[" | b"{" => others += 1,
                b")" | b"]" | b"}" => others -= 1,
                b"<" if others == 0 => angles += 1,
                b">" if others == 0 && self.text(at - 1) != b"-" => angles -= 1,
                _ => {}
            }
            if angles == 0 {
                return Some(at + 1);
            }
        }
        None
    }

    /// Whether the `(` at `open` starts an attribute's or a macro's arguments, not parameters.
    fn is_attribute(&self, open: usize) -> bool {
        let before = open.checked_sub(1).map_or(&b""[..], |i| self.text(i));
        matches!(before, b"alignas" | b"__declspec" | b"decltype") || is_annotation(before) || is_macro(before) || is_export(before)
    }

    /// Whether `word` is declared here, or an error if this isn't one item from start to end.
    fn check(&self, word: Option<&str>) -> Result<bool, &'static str> {
        let mut open: Vec<(&[u8], Brace)> = Vec::new();
        let mut named = false;
        // The item is over, and nothing may follow.
        let mut over = false;
        // Old C's `int f(a) int a; {`: the `;`s before the body are the parameters'.
        let mut old = false;
        // The parentheses that can hold parameters, a `=`, a `:` and a class's keyword so far.
        let (mut call, mut value, mut colon, mut key) = (None, false, false, false);
        let mut operator = false;
        let mut at = 0;
        while at < self.tokens.len() {
            let text = self.text(at);
            let top = open.is_empty();
            if self.tokens[at].what == Lexeme::Directive {
                let line = directive_line(self.src, self.tokens[at]).1;
                if top && !is_conditional(line) {
                    return Err("a directive stands in it, between declarations");
                }
                // A definition for each branch: the range is more than one of them.
                if top && over && matches!(line, b"else" | b"elif" | b"elifdef" | b"elifndef") {
                    return Err(SEVERAL);
                }
                at += 1;
                continue;
            }
            // `try { } catch (...) { }` as a function's body.
            if top && over && !(text == b"catch" || text == b";" && self.closes_body(at)) {
                return Err(SEVERAL);
            }
            if open.iter().all(|&(bracket, brace)| bracket != b"{" || brace == Brace::Value) {
                named |= word.is_some_and(|word| word.as_bytes() == text);
            }
            match text {
                b"{" => {
                    let brace = if !top {
                        Brace::Value
                    } else if old {
                        if self.text(at - 1) != b";" {
                            return Err(SEVERAL);
                        }
                        old = false;
                        Brace::Body
                    } else {
                        self.brace(at, call, value, colon, key)
                    };
                    open.push((text, brace));
                }
                b"(" | b"[" => {
                    // Another function among old C's parameters; `int (*f)();` is one of them.
                    if top && old && text == b"(" && at > 0 && self.is_word(at - 1) && self.text(at + 1) != b"*" {
                        return Err(SEVERAL);
                    }
                    if top && text == b"(" && !self.is_attribute(at) && call.is_none() {
                        call = Some(at);
                    }
                    open.push((text, Brace::Value));
                }
                b"}" | b")" | b"]" => {
                    let (bracket, brace) = open.pop().ok_or(HEAD_OR_TAIL)?;
                    if !matches!((bracket, text), (b"{", b"}") | (b"(", b")") | (b"[", b"]")) {
                        return Err(HEAD_OR_TAIL);
                    }
                    if open.is_empty() && text == b"}" {
                        self.goes_on(at + 1, brace)?;
                        over = brace == Brace::Body;
                    }
                }
                _ if !top => {}
                b"template" if self.text(at + 1) == b"<" => {
                    let next = self.after_angles(at + 1).ok_or("its template parameters can't be read")?;
                    at = next;
                    continue;
                }
                b"catch" => over = false,
                b"operator" => operator = true,
                b"=" if !operator => value = true,
                b":" if self.text(at + 1) == b":" => at += 1,
                b":" => {
                    let label = at.checked_sub(1).map_or(&b""[..], |i| self.text(i));
                    if matches!(label, b"public" | b"private" | b"protected" | b"signals" | b"slots" | b"Q_SIGNALS" | b"Q_SLOTS") {
                        return Err("an access label stands in it");
                    }
                    colon = true;
                }
                b";" => {
                    let more = at + 1 < self.tokens.len();
                    old |= more && !over && call.is_some_and(|open| self.is_old(open));
                    over = !old;
                }
                _ if is_tag_key(text) => key = true,
                _ => {}
            }
            at += 1;
        }
        if !open.is_empty() {
            return Err(HEAD_OR_TAIL);
        }
        if old { Err(SEVERAL) } else { Ok(named) }
    }

    /// `void f() { };`: the `;` at `at` ends nothing new.
    fn closes_body(&self, at: usize) -> bool {
        at > 0 && self.text(at - 1) == b"}" && at + 1 == self.tokens.len()
    }

    /// Whether the `(` at `open` holds only the names of old C's parameters, whose types follow it.
    fn is_old(&self, open: usize) -> bool {
        let names = (open + 1..self.tokens.len()).take_while(|&i| self.is_word(i) || self.text(i) == b",").count();
        let close = open + 1 + names;
        let alternate = (open + 1..close).enumerate().all(|(n, i)| self.is_word(i) == (n % 2 == 0));
        names % 2 == 1
            && alternate
            && self.text(close) == b")"
            && self.is_word(close + 1)
            && (self.is_word(close + 2) || self.text(close + 2) == b"*")
    }

    fn brace(&self, at: usize, call: Option<usize>, value: bool, colon: bool, key: bool) -> Brace {
        let before = (0..at).rev().find(|&i| self.tokens[i].what != Lexeme::Directive);
        let text = before.map_or(&b""[..], |i| self.text(i));
        // `requires { ... }`, and `requires requires (T t) { ... }`, but not `f() requires (A<T>) { ... }`.
        let mut opens = 0;
        let start = (0..at).rev().find(|&i| {
            match self.text(i) {
                b")" => opens += 1,
                b"(" => opens -= 1,
                _ => {}
            }
            opens == 0 && self.text(i) != b"("
        });
        let inner = |i: usize| i + 1 == at || i > 0 && matches!(self.text(i - 1), b"requires" | b"=" | b"&" | b"|" | b"!");
        if start.is_some_and(|i| self.text(i) == b"requires" && inner(i)) {
            return Brace::Requires;
        }
        if value {
            return Brace::Value;
        }
        // `struct __attribute__((packed)) {`, but not `struct a INIT(int b) {`.
        let attribute = text != b")" || start.is_some_and(|i| is_annotation(self.text(i)) || self.text(i) == b"alignas");
        if key && call.is_none() && (attribute || colon) {
            return Brace::Type;
        }
        let ends_name = before.is_some_and(|i| self.is_word(i)) && !is_qualifier(text) && text != b"try" || text == b">";
        // `Foo() : a{1} { }`
        if call.is_some() && colon && ends_name {
            return Brace::Value;
        }
        // `namespace a {`, `extern "C" {`, and otherwise `int x{3};`
        let scope = (0..at).any(|i| self.text(i) == b"namespace") || before.is_some_and(|i| self.tokens[i].what == Lexeme::Literal);
        if call.is_none() && ends_name && !scope { Brace::Value } else { Brace::Body }
    }

    /// Whether what stands at `at` may follow the `}` of `brace`.
    fn goes_on(&self, at: usize, brace: Brace) -> Result<(), &'static str> {
        let Some(at) = (at..self.tokens.len()).find(|&i| self.tokens[i].what != Lexeme::Directive) else { return Ok(()) };
        let rest = || (at..self.tokens.len()).map(|i| self.text(i));
        let fine = match brace {
            Brace::Body | Brace::Requires => true,
            // `} name = { 1 };`, and not a function after a class whose `;` is missing.
            Brace::Type => rest().take_while(|&text| text != b"=").all(|text| text != b"{"),
            Brace::Value => {
                let pair = [self.text(at), self.text(at + 1)];
                self.tokens[at].what == Lexeme::Punct && pair[0] != b"~" && !matches!(pair, [b"[", b"["] | [b":", b":"])
            }
        };
        if fine { Ok(()) } else { Err(SEVERAL) }
    }
}

#[cfg(test)]
mod tests {
    use super::doubt;

    fn check(item: &str, name: &str) -> Option<&'static str> {
        // The code around it must not matter.
        let src = format!("int before; // it's\n{item}\nint after(void);\n");
        let start = src.find(item).unwrap();
        let found = doubt(src.as_bytes(), start..start + item.len(), name, false);
        let crlf = src.replace('\n', "\r\n");
        let item = item.replace('\n', "\r\n");
        let start = crlf.find(&item).unwrap();
        let other = doubt(crlf.as_bytes(), start..start + item.len(), name, false);
        assert_eq!(other.is_some(), found.is_some(), "CRLF: {item}");
        found
    }

    #[test]
    fn one_item_is_safe() {
        for (item, name) in [
            ("int f(int a) { return a; }", "f"),
            ("int f(int a);", "f"),
            ("int a, b;", "a"),
            ("int a = 1, *b = &a, c[] = { 1, 2 };", "b"),
            ("struct S { int a; void f() { } } s, *t;", "s"),
            ("struct __attribute__((packed)) S { int a; } s;", "s"),
            ("typedef struct __attribute__((aligned(8))) { int a; } S;", "S"),
            ("typedef struct { int a; } PACKED S;", "S"),
            ("typedef int (*F)(int a, struct b *c);", "F"),
            ("template <typename T, int N = (3 > 2), class = E<T>>\nT f(T a) {\n  return a;\n}", "f"),
            ("template <class T> requires requires(T t) { t.a(); } && C<T>\nint f(T a) { return 1; }", "f"),
            ("int f(T a) requires (C<T>) { return 1; }", "f"),
            ("template <class T> concept C = requires(T t) { t.a(); } || D<T>;", "C"),
            ("EXPORT int API f(int a) NOEXCEPT { return a; }", "f"),
            ("EXPORT(int)\nf(void)\n{\n}", "f"),
            ("ATTR(1) static int f(int a) { return a; }", "f"),
            ("[[nodiscard]] constexpr auto f() const noexcept(true) -> int { return 1; }", "f"),
            ("Foo::Foo(int a) : a_{a}, b_(a), Base<int>{} { g(); }", "Foo"),
            ("Foo::Foo() try : a_(1) { } catch (const E &e) { } catch (...) { }", "Foo"),
            ("Foo::~Foo() = default;", "~Foo"),
            ("Foo &Foo::operator=(const Foo &a) { return *this; }", "operator="),
            ("bool operator()(int a) const { return a; }", "operator()"),
            ("int f(a, b) int a; char *b; { return a; }", "f"),
            ("TEST(Suite, Name) { EXPECT_EQ(1, 1); }", "TEST(Suite, Name)"),
            ("class API(1) Foo final : public Base<int(int)>, private B { public: Foo(); int a : 3; };", "Foo"),
            ("enum class E : int { A = 1, B };", "E"),
            ("namespace a::b { int f(); int g(); }", "b"),
            ("extern \"C\" int f(void) { return '}'; }", "f"),
            ("int f() {\n#ifdef A\n  if (a) {\n#else\n  {\n#endif\n  }\n  // }\n  g(\"}\");\n#if 0\n  don't {\n#endif\n}", "f"),
            ("int f() {\n#if A\n  if (a) {\n#endif\n  g();\n#if A\n  }\n#endif\n}", "f"),
            ("int f(int a\n#if A\n, int b\n#elif B\n, long b\n#endif\n) { return a; }", "f"),
            ("auto f = [](int a) { return a; };", "f"),
            ("const T x{ 1, { 2 } };", "x"),
        ] {
            assert_eq!(check(item, name), None, "{item}");
        }
    }

    #[test]
    fn a_neighbour_or_a_part_is_not() {
        for (item, name) in [
            ("LONG f(P* p);\nint next(int c)\n{\n  return 0;\n}", "next"),
            ("int f(int a) { }\nint next(int c) { }", "next"),
            ("int f(int a) { }\nint next;", "f"),
            ("int f(int a) { }\n~Foo();", "f"),
            ("int a;\nint b;", "b"),
            ("struct S {\n  void a() { }\n  void b() { }", "b"),
            ("void b() { }\n};", "b"),
            ("struct S { void b() { } };", "b"),
            ("struct S { int a; }\nint f(int a) { }", "S"),
            ("namespace a { }\nint f();", "a"),
            ("DISALLOW(Foo)\npublic:\nexplicit Foo(int a);", "Foo"),
            ("Q_OBJECT\npublic slots:\nvoid f();", "f"),
            ("int f(a) int a;\nint g(b) int b; { }", "f"),
            ("#include <a.h>\nint f();", "f"),
            ("int f()\n#if A\n{ }\n#else\n{ }\n#endif", "f"),
            ("int f() {\n#else\nint f(long a) {\n#endif\n}", "f"),
            ("int f() {\n#if A\n}\n#endif", "f"),
            ("int f() {\n#if A\n  if (a) {\n#endif\n}", "f"),
            ("int f(int a) {\n#if A\n  }\n  int g() {\n#elif B\n  }\n  int h() {\n#endif\n}", "f"),
            ("int f() { return a[1); }", "f"),
            ("", "f"),
        ] {
            assert!(check(item, name).is_some(), "{item}");
        }
    }

    #[test]
    fn a_define_is_one_whole_line() {
        let src = "#define A(x) \\\r\n  { x // b\r\n#define B 1\r\nint a;\r\n";
        let end = |text: &str| src.find(text).unwrap() + text.len();
        assert_eq!(doubt(src.as_bytes(), 0..end("{ x"), "A", true), None);
        assert_eq!(doubt(src.as_bytes(), 0..end("// b"), "A", true), None);
        for wrong in [0..end("A(x)"), 0..end("B 1"), 3..end("{ x"), end("B 1")..end("int a;")] {
            assert!(doubt(src.as_bytes(), wrong.clone(), "A", true).is_some(), "{wrong:?}");
        }
    }
}
