# symdex: a code-intelligence MCP server for Claude Code and AI coding agents

[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Rust 1.88+](https://img.shields.io/badge/rust-1.88%2B-orange.svg)](https://rustup.rs)
[![MCP server](https://img.shields.io/badge/MCP-server-6f42c1.svg)](https://modelcontextprotocol.io)

**symdex cuts the tokens AI coding agents spend reading code.** It is a local
[Model Context Protocol](https://modelcontextprotocol.io) (MCP) server, written in Rust, that uses
[tree-sitter](https://tree-sitter.github.io) to index a repository into symbols and the references
between them. Claude Code, or any other MCP client, can then fetch one function's source, a file's
signatures or a call graph instead of reading whole files.

In [the benchmark](#benchmark-token-savings), fetching functions with symdex took **95.8% fewer
tokens** than reading the files they are in.

- **Symbol-level code search:** find functions, classes, methods and types by name, and fetch only
  their source.
- **Find usages, callers and call graphs:** references are resolved across files through imports,
  each with a confidence score.
- **Symbol-level editing:** replace a whole function without the agent reading its file.
- **Rust, TypeScript, JavaScript, Python, Go, C, C++ and [Blood](https://blood-lang.org)**, in one index.
- **Fast and incremental:** 363 files indexed in 0.4 s; later runs redo only changed files.
- **Local:** the index is one file inside your repository. No embeddings, API key or database server.
- **Measured savings:** `symdex savings` shows the tokens and dollars saved.

**Contents:** [Quick start](#quick-start-claude-code) ·
[Other MCP clients](#use-with-other-mcp-clients) ·
[MCP tools](#mcp-tools) ·
[Benchmark](#benchmark-token-savings) ·
[Languages](#supported-languages) ·
[CLI](#command-line-usage) ·
[Token savings](#how-symdex-saves-tokens) ·
[Index](#how-the-code-index-works) ·
[FAQ](#faq) ·
[Contributing](#project-layout-and-contributing)

## Quick start: Claude Code

With [Rust](https://rustup.rs) 1.88 or later and Claude Code installed:

```sh
cargo install --locked --git https://github.com/jramirez-codes/symdex
symdex setup
```

Then restart any open Claude Code session. `symdex setup` does two things, for every project you
open as this user on this machine:

- registers the MCP server at user scope (`claude mcp add --scope user symdex -- … serve`);
- adds a `PreToolUse` hook, `symdex guard`, to `~/.claude/settings.json` (the previous file is kept
  beside it as `settings.json.before-symdex`).

Running it again is safe. `symdex setup --no-guard` leaves the hook out, and
`symdex setup --remove` undoes both. `CLAUDE_CONFIG_DIR` is respected.

### The guard hook

Claude tends to read code with `cat` and `grep` even when symdex is there. The
guard refuses `cat`, `sed`, `grep`, `rg`, `head` and the like on source files, and `Read` of a
whole source file, and tells Claude which symdex tool to use instead. These still pass:

- `Read` with `offset` and `limit` (the lines around an edit), `sed -i`, `git grep`, and readers
  fed by a pipe (`cargo test | tail`);
- files symdex doesn't index: other languages, Markdown and configuration, ignored or hidden
  files, and anything outside the project's repository;
- everything, in a project that isn't a git repository or where the symdex server isn't
  configured or is disabled.

It is a nudge, not a security boundary. To turn it off for a session, start Claude Code with
`SYMDEX_GUARD=off`.

## Use with other MCP clients

symdex speaks MCP over stdin/stdout, so it works with coding agents and editors that can launch a
local (stdio) MCP server. Install it as above, skip `symdex setup`, and have the client run
`symdex serve` in the repository. Many clients take this form:

```json
{ "mcpServers": { "symdex": { "command": "symdex", "args": ["serve"] } } }
```

If your client starts servers somewhere other than the repository, name it:
`"args": ["serve", "--root", "/path/to/repo"]`.

## MCP tools

| Tool | Returns |
| --- | --- |
| `get_repo_outline` | the indexed files: language, lines, symbol count, top-level symbols |
| `get_file_summary` | one file's symbols: id (`<file>::<qualified name>`, plus `#n` for a repeated name), kind, lines, signature, doc; no bodies |
| `get_symbol_source` | one symbol's source, by id or (qualified) name; or several at once with `ids`: one source block per id, in order, and a `<id> (not found)` block for an id that matches nothing instead of an error (up to 100 ids; `limit`, `max_tokens` and `cursor` page over them) |
| `search_symbols` | symbols by name, best match first: exact, prefix, substring, camelCase/snake_case subwords; filter by `kind` and `path` |
| `find_usages` | every reference to a symbol: line, the enclosing symbol (its id starts with the file) and its signature, most certain first |
| `get_callers` | the call sites of a function or method, the same way |
| `get_call_chain` | what a symbol calls (or, `direction: callers`, what calls it) transitively, to `depth` 3 (max 6), as an edge table with cycles marked |
| `get_editing_context` | what you need to edit a symbol in one call: its source plus the signatures of its callers, callees and the types it uses |
| `replace_symbol` | writes `source` over one symbol's whole source (by id, or name and `file`) without you reading the file, then reindexes the file; returns the symbol's new id, kind, lines and signature. When the replaced source also held other symbols (`b`, replacing `a` of `int a, b;`) that the new source leaves out, a note names them. Refuses when the file changed since it was indexed (fetch the symbol again and retry), when it is outside the repository, when `source` is empty or cut short by get_symbol_source's `… (N more lines)` marker (fetch it in full first), when the symbol's bytes aren't valid UTF-8, or, in C and C++, when its indexed lines may hold other code too (edit the file directly). The file is written to a temporary file and renamed over the old one, so hard links to it are broken and its owner and xattrs aren't kept; on Unix a read-only file is replaced too (on Windows it is refused) |

Every tool takes `limit`, `max_tokens` and `cursor` (pass a response's `next_cursor` back for the
next page) and `format` (NCX1 by default, below; `"format": "json"` for JSON), and says when it
cut its answer short (`truncated`). Tools that take a
symbol accept its `id` (from another tool) or a `name`, narrowed by `file`; a name that matches
several symbols is an error listing their ids. Answers are signatures and lines, never other
symbols' bodies. The outline's cursor holds its place while files are reindexed between pages.

## Benchmark: token savings

`./bench.sh [ROOT]` indexes ROOT (default: this repository) and counts cl100k tokens for 20 files and 60 of
their functions. Results on the nex repository (363 files, 6,311 symbols, indexed in 0.4 s):

| Instead of reading whole files | Whole files | Tool output | Saved |
| --- | ---: | ---: | ---: |
| `get_file_summary`, per file | 80,129 | 31,493 | 60.7% |
| `get_symbol_source`, per function | 240,387 | 10,130 | 95.8% |

| Tool | Calls | JSON | Compact | Saved |
| --- | ---: | ---: | ---: | ---: |
| `get_repo_outline` | 1 | 2,107 | 1,552 | 26.3% |
| `get_file_summary` | 20 | 41,960 | 31,493 | 24.9% |
| `get_symbol_source` | 60 | 11,082 | 10,130 | 8.6% |
| all | 81 | 55,149 | 43,175 | 21.7% |

`get_symbol_source` gains least from the compact format because its output is mostly source
code, which both formats send nearly as is.

## Supported languages

| Language | Files | Symbols | Imports resolved |
| --- | --- | --- | --- |
| Rust | `.rs` | functions, methods, structs, enums, unions, traits, impls, type aliases, consts, statics, macros, inline modules | `use` trees (`self`, `super`, `crate`, aliases, globs) and `mod` paths |
| TypeScript, TSX, JavaScript | `.ts` `.mts` `.cts` `.tsx` `.js` `.mjs` `.cjs` `.jsx` | functions (including arrow functions bound to a name), classes, methods, interfaces, type aliases, enums, module-level consts and variables | `import` (default, named, namespace) and `require`, for relative paths |
| Python | `.py` `.pyi` | functions, classes, methods, module-level constants, variables and type aliases | `import` and `from … import`, absolute and relative |
| Go | `.go` | functions, methods (named `Type.Method` by their receiver), structs, interfaces and their methods, type aliases, consts, package-level vars | package imports, by the directory the import path ends in |
| C | `.c` | functions, prototypes, structs, unions, enums, typedefs, file-scope variables and constants, `#define`s | `#include`, relative to the file, else by the path's trailing components |
| C++ | `.cc` `.cpp` `.cxx` `.c++` `.hh` `.hpp` `.hxx` `.h++` `.ipp` `.tpp` `.inl` and `.h` | all of C's, classes, methods (in the class and out of line), constructors, destructors, operators, namespaces, templates, `using` aliases, concepts | `#include`, `using namespace`, `using` declarations, namespace aliases |
| Blood | `.blood` | functions, methods (named `Type.method`), structs, enums, traits, impls, type aliases, consts, services, layers, bundles | none in the language: names resolve by `namespace` |

A header's language can't be told from its extension, so every `.h` is read with the C++ grammar,
which reads most C headers too. Include guards, enumerators and data members are not symbols, and an
anonymous namespace adds nothing to the names in it. A `#define` goes by its bare name wherever it
is written, and a `friend` function belongs to the namespace, not the class. Extensions are matched
in lowercase only: `FOO.C` or `Main.CPP` is not indexed.

Signatures never include bodies; docs are the language's own (Rust `///`, JSDoc, Python docstrings,
Go doc comments, the comments directly above a C or C++ symbol). A file with syntax errors still
gives the symbols that parse.

References (calls, types named, implementations) are resolved across files through each file's
imports first. Every edge has a confidence that says how its target was found: 1.0 through an
import (or a path naming the module), 0.95 a qualified name, 0.9 the same file, 0.85 a glob
import, 0.8 the same module (a Go package), 0.75 a module named by the qualifier, 0.6 the only
symbol of that name. A name imported from a module outside the repository (`os`, `fmt`,
`react`) makes no edge; one a repository module re-exports from another (a TS barrel, a
package's `__init__.py`) falls through to the steps after the import. Names never resolve across
languages (TypeScript, TSX and JavaScript count as one, and so do C and C++). A name still ambiguous across modules
is recorded at low confidence: an edge to each of up to five candidates, sharing 0.4.

**C and C++** have no build configuration here, so an `#include` makes everything in the files it
matches (and in what they include) visible. A system header resolves to nothing, unless the
repository has a file whose path ends in what is written (its own `string.h` is taken for
`<string.h>`). A name is looked up as C++ does: in the enclosing classes and namespaces from the
inside out, then through `using`. The body of a GoogleTest `TEST_F` is in its fixture class. A
qualified name that is found is 1.0 when it is visible and 0.95 when not, and 0.75 when only the end
of a symbol's name matches it (outer namespaces left out); a bare name or a method call on a value
is 0.9 in the same file, 0.85 when visible, else 0.6.

**Blood** symbols are named with their namespace (`shop.cart.Line.total`). A name written whole is
1.0, one in the reference's own namespace 0.95 with a qualifier and 0.9 or 0.8 without, and one from
`std`'s prelude 0.85. A service is indexed as an interface and a layer as a class that implements it.
`test` blocks are not symbols, so calls made only from tests are not listed. The grammar is Blood's
official one, copied into `vendor/`; Blood is pre-alpha, and code in a newer syntax than the copy may
be read only in part.

When a function, method, type or variable is both declared and defined, references mean the
definition: a call in `main.c` to `foo()`, declared in `foo.h`, is one edge to the `foo` in `foo.c`,
and `get_symbol_source` by name returns that one too (give `file` to get the prototype). `void
Foo::bar() {}` under `using namespace ns` is the definition of `ns::Foo::bar`. Another file's
`static` function is never meant, nor a macro that another source file (`.c`, `.cpp`) defines for
itself, and a macro named like a declared function gives way to it; only when one source file
includes others do the later ones see the macros of the earlier (and in C their `static` functions
too). A qualified name given to a tool may leave out outer namespaces (`Foo::bar` for `ns::Foo::bar`).

What it can't do:

- Overloads stay ambiguous, and argument types aren't looked at: after `using std::swap;`, `swap(x, y)`
  makes no edge to the `swap` in the namespace of `x`.
- A method call on a value goes by the method's name; the value's type isn't worked out.
- A static member called through a derived class (`Derived::create()`) makes no edge, not even with a
  `using Base::create;` in `Derived`. Calls follow a type alias (`typedef a::K T; T::make()`), but types
  in one don't (`T::Inner`).
- `search_symbols` finds a definition by a name its declaration gives it (`ns::Foo::bar` above) only
  when that name is typed in full.
- A definition in a file that doesn't include the header declaring it (an `.inl`) isn't paired with
  that declaration unless its name is written in full.
- Not seen: calls inside a `#define`; names in the arguments of an annotation macro (`GUARDED_BY(mu)`);
  an annotation macro on a line above a declaration in a namespace; macro calls on lines of their own
  above a method (`Q_PROPERTY(...)`).
- Macros aren't expanded. The usual export macros are read past, but code the parser can't read without
  expanding them can cost the symbols around it their namespace, or hide them: a comparison in a macro's
  arguments inside `template <...>`, or an `#if` in the middle of an expression or whose branches leave
  different numbers of braces open.
- A range can still be wrong after a macro the parser misreads. So for C and C++ `replace_symbol` first
  checks, in the original text, that the range is one whole declaration or definition, and refuses to
  write if it may not be (about 1 symbol in 1,000 over 27 repositories): edit the file directly then. It
  can't tell a macro call on the line above a declaration (`DECLARE_X(a)`) from a part of it, so look at
  what `get_symbol_source` returns and keep such a line.
- An old definition without a result type (`find(b) char *b; { }`) is no symbol in a `.c` file, nor is
  an `extern template` line in C++. In a `.c` file, what `#ifdef __cplusplus` holds is skipped.
- A namespace opened by a macro isn't known. A `using fmt::detail::cast;` whose full path finds nothing
  then means the visible `detail::cast` or `cast`, so without boost in the repository `using boost::swap;`
  can mean a global `swap` of your own, and `namespace fs = boost::filesystem;` your own `filesystem`
  (`std` is left out of this).

## Command-line usage

```sh
symdex index [ROOT]                 # index ROOT; later runs redo only changed files
symdex serve [--root ROOT]          # serve MCP on stdin/stdout, indexing on the first call
symdex outline [ROOT] [--prefix P]  # the files and their top-level symbols (NCX1; --format json for JSON)
symdex symbol NAME [--root ROOT] [--file F]   # one symbol's source
symdex savings [--verbose] [--json] [--model M] [--utc] [--reset]   # tokens saved
symdex setup [--no-guard] [--remove]   # set up Claude Code (below)
```

ROOT defaults to the git work tree you are in (else the current directory). The index lives in
`ROOT/.symdex/index.snap` (`--db PATH` to put it elsewhere); the directory ignores itself, so
it never shows in `git status`. Files `.gitignore` hides are not indexed. A file edited or
deleted while `serve` runs is brought up to date the moment a tool reads or lists it, so answers
always match the files on disk. A file created while it runs is indexed when a tool asks for it
by path; until then it is missing from the outline and from searches by name (the next `serve`
or `symdex index` picks it up). A corrupt index, or one of an older format, is rebuilt.
`serve` started outside any git repository without `--root` indexes nothing and answers every
tool call with an error saying so. `file` arguments may be repository-relative or absolute.

## How symdex saves tokens

**Wire format.** Responses are sent as NCX1: each table a header line
(`NCX1 tool=get_file_summary table=symbols rows=28 fields=id,kind,lines,signature,doc`) followed by
tab-separated rows, each text block a header and its raw text. It is modeled on gortex's GCX1
and round-trips exactly; the spec is [`docs/wire-format.md`](docs/wire-format.md).

**Counting.** Tokens are counted with tiktoken's cl100k_base (a characters / 4 estimate if it
can't be loaded), on the bytes actually sent.

**The ledger** is honest about what was saved: a call is credited with the whole files it
stands in for (`get_symbol_source` for a function stands in for its file; with `ids`, each distinct file
once), each file at most
once per session and at most 8 files per call, and a call that credits no new file books
nothing. Each session appends one JSON line per credited call to its own file in
`$XDG_DATA_HOME/symdex/ledger/` (`~/.local/share/…`; `~/Library/Application Support/…`
on macOS, `%APPDATA%\…` on Windows; `SYMDEX_LEDGER_DIR` to put it elsewhere), so
concurrent servers never step on each other; lines that can't be read are skipped.

**`symdex savings`** adds it up for Today, Last 7 days and All time (local days, or
`--utc`): a bar, the percent saved, saved / whole-file tokens, and USD at a model's input price
(`--model`, default `claude-opus-5-5`; `SYMDEX_USD_PER_MTOK` overrides the price).
`--verbose` breaks each bucket down by tool, `--json` prints the same as JSON (a stable shape:
`nex-host savings` passes through to it), `--reset` clears the ledger.

## How the code index works

The index is one snapshot file: a header (magic, format version, payload length, blake3 of the
payload) and the whole index, postcard-encoded: every file's record with its content hash, the
symbols, the raw references and the resolved edges. A reader loads it and builds hash maps
(by id, name, qualified name, file) and edge lists both ways; lookups don't touch the disk.

- **Atomic writes.** A write goes to a temporary file in the same directory, is fsynced, then
  renamed over the snapshot, so a reader sees the old index or the new one, never part of one.
  A run killed between storing files and resolving edges leaves the edges marked stale, and the
  next run resolves them.
- **Many processes.** Writers (`symdex index`, or a `serve` updating a file) take a lock on
  `index.snap.lock` and start from the latest snapshot on disk, so concurrent runs never lose
  each other's changes. Readers never lock: each `serve` (one per agent) checks the file's
  length, mtime, inode and header checksum before every call and loads it again when another
  process replaced it.
- **Bad files.** A snapshot that fails any check (magic, version, length, checksum, payload)
  reads as an empty index when opened, so the next run indexes everything again and replaces it;
  a `serve` that already holds a good index keeps it and writes it back.

On the nex repository (361 files, 6,273 symbols, 28,283 edges, release build on Linux): indexing
takes 0.27 s, a run with nothing changed 19 ms; the snapshot is 8 MiB and loads in 45 ms
into about 24 MiB. Measure it with
`SYMDEX_BENCH_ROOT=ROOT cargo test --release --lib -- --ignored --nocapture bench_index_this_repo`.

## FAQ

### How do I reduce Claude Code token usage on a large codebase?

Much of an agent's context goes to files it reads for one function. symdex gives Claude Code tools
that return just that function, or just a file's signatures, and its [guard hook](#the-guard-hook)
steers Claude to them when it reaches for `cat` or `grep`. How much you save depends on your
repository and tasks; `symdex savings` reports it.

### How is this different from grep or reading files?

`grep` matches text; symdex knows symbols. It returns a function's exact source, tells a call from
a mention of the same name, and follows callers and callees across files. For Markdown,
configuration and languages it doesn't index, `grep` is still the right tool.

### Is it semantic search or RAG?

No. There are no embeddings and no vector database. symdex parses code with tree-sitter and looks
symbols up by name and reference, so results are exact source from the files on disk.

### Does my code leave my machine?

symdex runs locally and doesn't upload your code. What its tools return goes to your MCP client,
which sends it to whichever model you use, as with any file the agent reads.

### Do I have to re-index after editing code?

No. Edited and deleted files are brought up to date when a tool reads them. A file created while the
server runs is picked up when a tool asks for it by path, or at the next `serve` or `symdex index`.

## Project layout and contributing

See the module map at the top of [`src/lib.rs`](src/lib.rs). Languages are tree-sitter tags
queries (`src/lang/queries/*.scm`) plus a small `Language` implementation; tools, languages and
encoders each register from their own file.

Issues and pull requests are welcome. CI runs these on Linux and Windows (formatting on Linux only):

```sh
cargo fmt --all --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

## License

[MIT](LICENSE)
