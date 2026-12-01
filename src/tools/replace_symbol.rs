//! `replace_symbol`: Replace one symbol's whole source with new text, without reading its file.

use serde_json::Value;

use crate::ctx::Ctx;
use crate::tools::{Args, Tool, schema, selector_props};
use crate::wire::ToolResult;
use crate::{Error, Result};

pub struct ReplaceSymbol;

impl Tool for ReplaceSymbol {
    fn name(&self) -> &'static str {
        "replace_symbol"
    }

    fn description(&self) -> &'static str {
        "Replace one symbol's whole source with new text, without reading its file."
    }

    fn schema(&self) -> Value {
        schema(Value::Object(selector_props()), &[])
    }

    /// Writing needs `&mut Ctx`: the dispatcher calls [`run_mut`](Tool::run_mut).
    fn run(&self, _ctx: &Ctx, _args: Args) -> Result<ToolResult> {
        Err(Error::InvalidArgs("replace_symbol writes files: call it through run_mut".into()))
    }

    fn run_mut(&self, _ctx: &mut Ctx, _args: Args) -> Result<ToolResult> {
        Err(Error::InvalidArgs("replace_symbol is not built yet".into()))
    }
}
