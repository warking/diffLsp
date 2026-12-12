use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use super::{Query, Range, Symbol};

pub(super) fn initialize(folder: &Value, deno: bool) -> Value {
    let mut params = json!({
        "processId":std::process::id(), "rootUri":folder["uri"], "workspaceFolders":[folder],
        "capabilities":{
            "general":{"positionEncodings":["utf-16"]},
            "workspace":{"workspaceFolders":true, "configuration":true},
            "textDocument":{
                "synchronization":{}, "documentHighlight":{}, "references":{},
                "documentSymbol":{
                    "hierarchicalDocumentSymbolSupport":true,
                    "symbolKind":{"valueSet": (1..=26).collect::<Vec<_>>()}
                }
            }
        }
    });
    if deno {
        params["initializationOptions"] = json!({"enable":true});
    }
    json!({"jsonrpc":"2.0", "id":1, "method":"initialize", "params":params})
}

pub(super) fn query(id: u64, query: Query, uri: &str, references: bool) -> Value {
    let mut params = json!({"textDocument":{"uri":uri}});
    let method = match query {
        Query::Symbols => "textDocument/documentSymbol",
        Query::Highlights(line, column) => {
            params["position"] = json!({"line":line, "character":column});
            if references {
                params["context"] = json!({"includeDeclaration":true});
                "textDocument/references"
            } else {
                "textDocument/documentHighlight"
            }
        }
    };
    json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params})
}

pub(super) fn answer(request: &Value, folder: &Value) -> Value {
    let id = &request["id"];
    let result = match request["method"].as_str().unwrap_or_default() {
        "workspace/configuration" => {
            let items = request["params"]["items"].as_array().map_or(0, Vec::len);
            Value::Array(vec![Value::Null; items])
        }
        "workspace/workspaceFolders" => json!([folder]),
        "client/registerCapability"
        | "client/unregisterCapability"
        | "window/workDoneProgress/create"
        | "window/showMessageRequest" => Value::Null,
        _ => {
            return json!({"jsonrpc":"2.0", "id":id, "error":{"code":-32601, "message":"Method not found"}});
        }
    };
    json!({"jsonrpc":"2.0", "id":id, "result":result})
}

pub(super) fn result(message: &Value) -> Result<&Value> {
    if let Some(error) = message.get("error") {
        bail!(
            "LSP: {}",
            error["message"].as_str().unwrap_or("request failed")
        );
    }
    message.get("result").context("LSP response missing result")
}

pub(super) fn unsupported(message: &Value) -> bool {
    let error = &message["error"];
    if error["code"] == -32601 {
        return true;
    }
    let Some(reason) = error["message"].as_str() else {
        return false;
    };
    let reason = reason.to_ascii_lowercase();
    [
        "not supported",
        "unsupported",
        "not implemented",
        "method not found",
    ]
    .iter()
    .any(|s| reason.contains(s))
}

fn position(pos: &Value) -> Option<(usize, usize)> {
    let number = |key: &str| usize::try_from(pos[key].as_u64()?).ok();
    Some((number("line")?, number("character")?))
}

pub(super) fn ranges(raw: &Value, uri: &str, references: bool) -> Vec<Range> {
    raw.as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| {
            // documentHighlight is local by definition. Locations, in contrast,
            // must explicitly identify this document; never assume a missing URI.
            if (references || item.get("uri").is_some()) && item["uri"] != uri {
                return None;
            }
            let range = &item["range"];
            let start = position(&range["start"])?;
            let end = position(&range["end"])?;
            (start < end).then_some(Range { start, end })
        })
        .collect()
}

fn symbol(item: &Value, uri: &str) -> Option<Symbol> {
    let kind = match item["kind"].as_u64()? {
        5 => "class",
        6 => "method",
        9 => "constructor",
        10 => "enum",
        11 => "interface",
        12 => "function",
        23 => "struct",
        25 => "operator",
        _ => return None,
    };
    let name = item["name"].as_str().filter(|s| !s.is_empty())?;
    let location = &item["location"];
    if location.get("uri").is_some() && location["uri"] != uri {
        return None;
    }
    let (line, column) = position(&location["range"]["start"])
        .or_else(|| position(&item["selectionRange"]["start"]))
        .or_else(|| position(&item["range"]["start"]))?;
    Some(Symbol {
        name: name.into(),
        kind: kind.into(),
        line,
        column,
    })
}

pub(super) fn symbols(raw: &Value, uri: &str) -> Vec<Symbol> {
    fn visit(items: &Value, uri: &str, out: &mut Vec<Symbol>) {
        for item in items.as_array().into_iter().flatten() {
            if let Some(symbol) = symbol(item, uri) {
                out.push(symbol);
            }
            // Containers such as modules and impl blocks need not be selectable.
            visit(&item["children"], uri, out);
        }
    }
    let mut out = Vec::new();
    visit(raw, uri, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reference_locations_need_same_uri_and_valid_range() {
        let range = json!({"start":{"line":0,"character":2}, "end":{"line":0,"character":9}});
        let items = json!([
            {"uri":"file:///new/x", "range":range},
            {"range":range},
            {"uri":"file:///old/x", "range":range},
            {"uri":"file:///old/x", "range":{"start":range["start"]}}
        ]);
        assert_eq!(
            ranges(&items, "file:///old/x", true),
            [Range {
                start: (0, 2),
                end: (0, 9)
            }]
        );
    }

    #[test]
    fn flatten_through_modules_and_prefer_selection() {
        let start = json!({"line":1,"character":3});
        let raw = json!([
            {"name":"mod", "kind":2, "range":{"start":start}, "children":[
                {"name":"Thing", "kind":23, "range":{"start":start}, "selectionRange":{"start":{"line":2,"character":4}}}
            ]},
            {"name":"run", "kind":12, "location":{"uri":"file:///x", "range":{"start":start}}},
            {"name":"elsewhere", "kind":12, "location":{"uri":"file:///y", "range":{"start":start}}}
        ]);
        assert_eq!(
            symbols(&raw, "file:///x"),
            [
                Symbol {
                    name: "Thing".into(),
                    kind: "struct".into(),
                    line: 2,
                    column: 4
                },
                Symbol {
                    name: "run".into(),
                    kind: "function".into(),
                    line: 1,
                    column: 3
                },
            ]
        );
    }
}
