//! `replace_symbol`: Replace one symbol's whole source with new text, without reading its file.

use serde_json::{Value, json};

use crate::ctx::Ctx;
use crate::tools::tables::lines;
use crate::tools::{Args, Tool, req_str, schema, selector, selector_props};
use crate::wire::{Block, Cell, ColType, Table, TextBlock, ToolResult};
use crate::{Error, Result};

pub struct ReplaceSymbol;

/// Whether any line of `text` is the line get_symbol_source puts where it cut a symbol short.
/// Any line, not only the last: an agent may add lines after the marker, and the lines it stands
/// for would still be lost.
fn truncated(text: &str) -> bool {
    text.lines().any(|line| {
        line.trim()
            .strip_prefix("… (")
            .and_then(|rest| rest.strip_suffix(" more lines)"))
            .is_some_and(|count| !count.is_empty() && count.bytes().all(|b| b.is_ascii_digit()))
    })
}

impl Tool for ReplaceSymbol {
    fn name(&self) -> &'static str {
        "replace_symbol"
    }

    fn description(&self) -> &'static str {
        "Replace one symbol's whole source (by id, or name and file) with new text, without reading its file. Refuses if the file changed since it was indexed, and in C and C++ if the symbol's indexed lines may hold other code too (a macro misled the parser): nothing is written then, so edit the file directly. Returns the symbol's new id, lines and signature, with a note naming any other symbols the replaced source held (`b`, replacing `a` of `int a, b;`) that the new source leaves out. Refuses source cut short by get_symbol_source's '… (N more lines)' marker."
    }

    fn schema(&self) -> Value {
        let mut props = selector_props();
        props.insert(
            "source".into(),
            json!({"type": "string", "description": "The symbol's complete new source: exactly the text get_symbol_source returns for it, edited. If that output was cut short (it has a line '… (N more lines)'), fetch it in full first: truncated source is refused."}),
        );
        schema(Value::Object(props), &["source"])
    }

    /// Writing needs `&mut Ctx`: the dispatcher calls [`run_mut`](Tool::run_mut).
    fn run(&self, _ctx: &Ctx, _args: Args) -> Result<ToolResult> {
        Err(Error::InvalidArgs("replace_symbol writes files: call it through run_mut".into()))
    }

    fn run_mut(&self, ctx: &mut Ctx, args: Args) -> Result<ToolResult> {
        let text = req_str(&args, "source")?;
        if truncated(&text) {
            return Err(Error::InvalidArgs(
                "source holds get_symbol_source's truncation marker '… (N more lines)': it is cut short. Fetch the symbol in full (a larger max_tokens) and send all of it, edited".into(),
            ));
        }
        let selector = selector(ctx.store.root(), &args)?;
        let Ctx { store, langs, .. } = ctx;
        let replaced = crate::edit::replace_symbol(store.as_mut(), langs, &selector, &text)?;

        let mut table = Table::new(
            "replaced",
            &[
                ("id", ColType::Str),
                ("kind", ColType::Str),
                ("lines", ColType::Str),
                ("signature", ColType::Str),
                ("old_id", ColType::Str),
                ("old_lines", ColType::Str),
            ],
        );
        let mut row: Vec<Cell> = match replaced.new {
            Some(new) => vec![new.id.into(), new.kind.as_str().into(), lines(&new.span).into(), new.signature.into()],
            None => vec![Cell::Null, Cell::Null, Cell::Null, Cell::Null],
        };
        row.extend([replaced.old.id.into(), lines(&replaced.old.span).into()]);
        table.push(row);
        let mut blocks = vec![Block::Table(table)];
        let removed = (!replaced.removed.is_empty()).then(|| {
            let names = replaced.removed.join(", ");
            format!("the replaced source also held these symbols, which the new source left out: {names}")
        });
        let notes: Vec<String> = [replaced.note, removed].into_iter().flatten().collect();
        if !notes.is_empty() {
            let text = notes.join("\n");
            blocks.push(Block::Text(TextBlock { label: "note".into(), lang: None, text }));
        }
        Ok(ToolResult { blocks, files: vec![replaced.old.file], ..ToolResult::default() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::Path;

    use crate::mcp::dispatch::handle;
    use crate::mcp::protocol::Request;
    use crate::query::test_support::repo_ctx;
    use crate::tools::registry::Registry;

    const A: &str = "pub fn one() -> u32 {\n    1\n}\n\npub fn two() -> u32 {\n    2\n}\n";

    fn disk(root: &Path, file: &str) -> String {
        std::fs::read_to_string(root.join(file)).unwrap()
    }

    /// The result's one table, which must be named `replaced` and hold one row.
    fn row(result: &ToolResult) -> &[Cell] {
        let [Block::Table(table)] = result.blocks.as_slice() else { panic!("{result:?}") };
        assert_eq!(table.name, "replaced");
        let [row] = table.rows.as_slice() else { panic!("{table:?}") };
        row
    }

    #[test]
    fn replaces_by_id() {
        let (dir, mut ctx) = repo_ctx(&[("src/a.rs", A)]);
        let args = json!({"id": "src/a.rs::one", "source": "pub fn one(x: u32) -> u32 {\n    x\n}"});
        let result = ReplaceSymbol.run_mut(&mut ctx, args).unwrap();
        let expected: Vec<Cell> = ["src/a.rs::one", "function", "1-3", "pub fn one(x: u32) -> u32", "src/a.rs::one", "1-3"].map(Cell::from).into();
        assert_eq!(row(&result), expected);
        assert_eq!(result.files, ["src/a.rs"]);
        assert_eq!(disk(dir.path(), "src/a.rs"), "pub fn one(x: u32) -> u32 {\n    x\n}\n\npub fn two() -> u32 {\n    2\n}\n");
    }

    #[test]
    fn replaces_by_name_and_file() {
        let (_dir, mut ctx) = repo_ctx(&[("src/a.rs", A)]);
        let args = json!({"name": "two", "file": "./src/a.rs", "source": "pub fn two() -> u32 { 22 }"});
        let result = ReplaceSymbol.run_mut(&mut ctx, args).unwrap();
        let row = row(&result);
        assert_eq!((&row[0], &row[2]), (&Cell::from("src/a.rs::two"), &Cell::from("5-5")));
    }

    #[test]
    fn ambiguous_name() {
        const DUP: &str = "pub fn dup() {}\n";
        let (dir, mut ctx) = repo_ctx(&[("src/a.rs", DUP), ("src/b.rs", DUP)]);
        match ReplaceSymbol.run_mut(&mut ctx, json!({"name": "dup", "source": "pub fn dup() { }"})) {
            Err(Error::InvalidArgs(msg)) => assert!(msg.contains("src/a.rs::dup"), "{msg}"),
            other => panic!("{other:?}"),
        }
        for file in ["src/a.rs", "src/b.rs"] {
            assert_eq!(disk(dir.path(), file), DUP, "{file}");
        }
    }

    #[test]
    fn unknown_id() {
        let (_dir, mut ctx) = repo_ctx(&[("src/a.rs", A)]);
        let result = ReplaceSymbol.run_mut(&mut ctx, json!({"id": "src/a.rs::nope", "source": "pub fn nope() {}"}));
        assert!(matches!(result, Err(Error::NotFound(_))), "{result:?}");
    }

    #[test]
    fn notes_a_write_with_no_symbol_after_it() {
        let (_dir, mut ctx) = repo_ctx(&[("src/a.rs", A)]);
        let result = ReplaceSymbol.run_mut(&mut ctx, json!({"id": "src/a.rs::one", "source": "// nothing here"})).unwrap();
        let [Block::Table(table), Block::Text(note)] = result.blocks.as_slice() else { panic!("{result:?}") };
        let [row] = table.rows.as_slice() else { panic!("{table:?}") };
        assert_eq!(row[..4], [Cell::Null, Cell::Null, Cell::Null, Cell::Null]);
        assert_eq!(row[4], Cell::from("src/a.rs::one"));
        assert_eq!(note.label, "note");
        assert!(note.text.contains("src/a.rs was written"), "{}", note.text);
    }

    #[test]
    fn bad_arguments() {
        let (dir, mut ctx) = repo_ctx(&[("src/a.rs", A)]);
        for args in
            [json!({"id": "src/a.rs::one"}), json!({"id": "src/a.rs::one", "source": 1}), json!({"name": "one", "file": "../x.rs", "source": "x"})]
        {
            let result = ReplaceSymbol.run_mut(&mut ctx, args.clone());
            assert!(matches!(result, Err(Error::InvalidArgs(_))), "{args}: {result:?}");
        }
        let result = ReplaceSymbol.run(&ctx, json!({"id": "src/a.rs::one", "source": "x"}));
        assert!(matches!(result, Err(Error::InvalidArgs(_))), "{result:?}");
        assert_eq!(disk(dir.path(), "src/a.rs"), A);
        assert!(!dir.path().join("../x.rs").exists());
    }

    const TRUNCATED: [&str; 3] =
        ["pub fn one() -> u32 {\n… (2 more lines)", "pub fn one() -> u32 {\n… (12 more lines)\n", "pub fn one() -> u32 {\n    … (2 more lines)\n}\n"];

    #[test]
    fn refuses_truncated_source() {
        let (dir, mut ctx) = repo_ctx(&[("src/a.rs", A)]);
        for source in TRUNCATED {
            let result = ReplaceSymbol.run_mut(&mut ctx, json!({"id": "src/a.rs::one", "source": source}));
            assert!(matches!(result, Err(Error::InvalidArgs(_))), "{source:?}: {result:?}");
            assert_eq!(disk(dir.path(), "src/a.rs"), A, "{source:?}");
        }
    }

    #[test]
    fn truncated_spots_only_the_marker() {
        for source in TRUNCATED {
            assert!(truncated(source), "{source:?}");
        }
        for source in ["fn a() {}", "// … (2 more lines) here\nfn a() {}", "… (more lines)", "… (2 lines)"] {
            assert!(!truncated(source), "{source:?}");
        }
    }

    /// A `replace_symbol` call through the dispatcher: its text and `isError`.
    fn dispatch(ctx: &mut Ctx, arguments: Value) -> (String, bool) {
        let params = json!({"name": "replace_symbol", "arguments": arguments});
        let request = Request { id: Some(json!(1)), method: "tools/call".into(), params };
        let reply = handle(ctx, &Registry::all(), request).unwrap();
        let result = &reply["result"];
        (result["content"][0]["text"].as_str().unwrap().to_string(), result["isError"].as_bool().unwrap())
    }

    #[test]
    fn through_the_dispatcher() {
        let args = json!({"id": "src/a.rs::one", "source": "pub fn one() -> u32 { 1 }"});

        let (dir, mut ctx) = repo_ctx(&[("src/a.rs", A)]);
        let mut json_args = args.clone();
        json_args["format"] = json!("json");
        let (text, is_error) = dispatch(&mut ctx, json_args);
        assert!(!is_error, "{text}");
        let reply: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            reply["blocks"][0],
            json!({"type": "table", "name": "replaced", "rows": [{
                "id": "src/a.rs::one", "kind": "function", "lines": "1-1", "signature": "pub fn one() -> u32",
                "old_id": "src/a.rs::one", "old_lines": "1-3"
            }]})
        );

        let (text, is_error) = dispatch(&mut ctx, args.clone());
        assert!(!is_error, "{text}");
        assert!(text.starts_with("NCX1"), "{text}");

        // Someone else writes the file: the write is refused, not refreshed and retried.
        let external = "pub fn one() -> u32 {\n    100\n}\n";
        std::fs::write(dir.path().join("src/a.rs"), external).unwrap();
        let (text, is_error) = dispatch(&mut ctx, args);
        assert!(is_error, "{text}");
        assert!(text.contains("changed since it was indexed"), "{text}");
        assert_eq!(disk(dir.path(), "src/a.rs"), external);
    }

    #[test]
    fn schema_requires_source() {
        let schema = ReplaceSymbol.schema();
        assert_eq!(schema["required"], json!(["source"]));
        for key in ["id", "name", "file", "source"] {
            assert!(schema["properties"].get(key).is_some(), "{key}");
        }
        assert_eq!(
            schema["properties"]["source"]["description"],
            "The symbol's complete new source: exactly the text get_symbol_source returns for it, edited. If that output was cut short (it has a line '… (N more lines)'), fetch it in full first: truncated source is refused."
        );
    }

    #[test]
    fn is_named_replace_symbol() {
        assert_eq!(ReplaceSymbol.name(), "replace_symbol");
    }

    #[test]
    fn notes_the_other_symbols_it_removed() {
        let (_dir, mut ctx) = repo_ctx(&[("a.c", "int a, b, c;\n")]);
        let result = ReplaceSymbol.run_mut(&mut ctx, json!({"id": "a.c::a", "source": "int a;"})).unwrap();
        let [Block::Table(_), Block::Text(note)] = result.blocks.as_slice() else { panic!("{result:?}") };
        assert_eq!(note.label, "note");
        assert_eq!(note.text, "the replaced source also held these symbols, which the new source left out: b, c");
        assert!(ReplaceSymbol.description().contains("a note naming any other symbols"));
    }
}
