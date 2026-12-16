//! The npm TypeScript SDK speaks tsserver, not JSON-RPC. Input is one JSON
//! request per line. Responses use the same Content-Length framing as LSP.
use super::{Location, Lookup, Query, Range, Reply, Request, Summary, Symbol, sorted_locations};
use anyhow::anyhow;
use serde_json::{Value, json};
use std::{borrow::Cow, path::Path};

/// Gets no response; `seq` must differ from the wire IDs of queries.
pub(super) fn open(seq: u64, file: &Path, text: &str) -> Value {
    json!({"seq":seq,"type":"request","command":"open","arguments":{"file":file,"fileContent":text}})
}

/// Gets no response; `seq` must differ from the wire IDs of queries.
pub(super) fn close(seq: u64, file: &Path) -> Value {
    json!({"seq":seq,"type":"request","command":"close","arguments":{"file":file}})
}

pub(super) fn query(id: u64, query: Query, file: &Path) -> Value {
    let mut arguments = json!({"file":file});
    if let Some((line, column)) = query.position() {
        arguments["line"] = (line + 1).into();
        arguments["offset"] = (column + 1).into();
    }
    let command = match query {
        Query::Symbols => "navtree",
        Query::Highlights(..) => {
            arguments["filesToSearch"] = json!([file]);
            "documentHighlights"
        }
        Query::Hover(..) => "quickinfo",
        Query::Lookup(Lookup::Definition, ..) => "definition",
        Query::Lookup(Lookup::References, ..) => "references",
    };
    json!({"seq":id,"type":"request","command":command,"arguments":arguments})
}

/// Decodes the response to `request` about `file`.
pub(super) fn reply(request: Request, message: &Value, file: &Path) -> Reply {
    let id = request.id;
    if message["success"] != true {
        // quickinfo fails with "No content available" when there is nothing to show.
        if let Query::Hover(..) = request.query {
            return Reply::Hover(id, Ok(None));
        }
        let reason = message["message"].as_str().unwrap_or("request failed");
        return request.error(anyhow!("tsserver: {reason}"));
    }
    let body = &message["body"];
    match request.query {
        Query::Highlights(..) => Reply::Highlights(id, Ok(ranges(body, file))),
        Query::Symbols => Reply::Symbols(id, Ok(symbols(body))),
        Query::Lookup(kind, ..) => Reply::Locations(id, Ok(locations(body, kind))),
        Query::Hover(..) => Reply::Hover(id, Ok(summary(body))),
    }
}

fn position(pos: &Value) -> Option<(usize, usize)> {
    let index = |key: &str| usize::try_from(pos[key].as_u64()?).ok()?.checked_sub(1);
    Some((index("line")?, index("offset")?))
}

fn locations(body: &Value, kind: Lookup) -> Vec<Location> {
    let spans = match kind {
        Lookup::Definition => body,
        Lookup::References => &body["refs"],
    };
    sorted_locations(spans.as_array().into_iter().flatten().filter_map(|span| {
        let path = Path::new(span["file"].as_str()?);
        if !path.is_absolute() {
            return None;
        }
        let (line, column) = position(&span["start"])?;
        Some(Location {
            path: path.into(),
            line,
            column,
            end: position(&span["end"]),
        })
    }))
}

fn ranges(body: &Value, file: &Path) -> Vec<Range> {
    body.as_array()
        .into_iter()
        .flatten()
        .filter(|doc| doc["file"].as_str().map(Path::new) == Some(file))
        .flat_map(|doc| doc["highlightSpans"].as_array().into_iter().flatten())
        .filter_map(|span| {
            let start = position(&span["start"])?;
            let end = position(&span["end"])?;
            // As VS Code reads tsserver: only written references are writes.
            let write = span["kind"] == "writtenReference";
            (start < end).then_some(Range { start, end, write })
        })
        .collect()
}

/// Either a plain string or an array of SymbolDisplayPart.
fn display(value: &Value) -> Cow<'_, str> {
    match value {
        Value::String(text) => Cow::Borrowed(text),
        Value::Array(parts) => parts.iter().filter_map(|p| p["text"].as_str()).collect(),
        _ => Cow::Borrowed(""),
    }
}

fn summary(body: &Value) -> Option<Summary> {
    let code = body["displayString"].as_str().unwrap_or_default().trim();
    let mut docs = display(&body["documentation"]).trim().to_owned();
    let mut separator = "\n\n";
    for tag in body["tags"].as_array().into_iter().flatten() {
        let Some(name) = tag["name"].as_str() else {
            continue;
        };
        if !docs.is_empty() {
            docs.push_str(separator);
        }
        separator = "\n";
        docs.push('@');
        docs.push_str(name);
        let text = display(&tag["text"]);
        let text = text.trim();
        if !text.is_empty() {
            docs.push(' ');
            docs.push_str(text);
        }
    }
    (!code.is_empty() || !docs.is_empty()).then(|| Summary {
        code: code.into(),
        docs,
    })
}

/// The navtree kinds offered as symbols.
const KINDS: &[&str] = &[
    "class",
    "method",
    "constructor",
    "enum",
    "interface",
    "function",
    "local function",
];

fn symbols(tree: &Value) -> Vec<Symbol> {
    fn visit(node: &Value, out: &mut Vec<Symbol>) {
        if let Some(kind) = node["kind"]
            .as_str()
            .and_then(|kind| KINDS.iter().copied().find(|k| *k == kind))
            && let Some(name) = node["text"].as_str()
            && let Some((line, column)) = position(&node["nameSpan"]["start"])
                .or_else(|| position(&node["spans"][0]["start"]))
        {
            out.push(Symbol {
                name: name.into(),
                kind,
                line,
                column,
            });
        }
        for child in node["childItems"].as_array().into_iter().flatten() {
            visit(child, out);
        }
    }
    let mut out = Vec::new();
    visit(tree, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn native_lookups_include_declarations_and_other_files() {
        let root = std::env::current_dir().unwrap();
        let a = root.join("a.ts");
        let b = root.join("b.ts");
        let def = query(2, Query::Lookup(Lookup::Definition, 0, 3), &b);
        assert_eq!(def["command"], "definition");
        assert_eq!(def["arguments"], json!({"file":b,"line":1,"offset":4}));
        let refs = query(3, Query::Lookup(Lookup::References, 0, 3), &b);
        assert_eq!(refs["command"], "references");
        assert!(refs["arguments"].get("filesToSearch").is_none());
        let declaration = json!({"file":a,"start":{"line":2,"offset":5},"isDefinition":true});
        let usage = json!({"file":b,"start":{"line":1,"offset":4}});
        let defs = locations(&json!([declaration]), Lookup::Definition);
        assert_eq!((&defs[0].path, defs[0].line, defs[0].column), (&a, 1, 4));
        let span = json!({"file":a,"start":{"line":2,"offset":5},"end":{"line":2,"offset":11}});
        assert_eq!(
            locations(&json!([span]), Lookup::Definition)[0].end,
            Some((1, 10))
        );
        let body = json!({"refs":[usage, declaration, usage,
            {"file":a,"start":{"line":0,"offset":1}},
            {"file":"relative.ts","start":{"line":1,"offset":1}}]});
        let got = locations(&body, Lookup::References);
        assert_eq!(
            got.iter()
                .map(|l| (&l.path, l.line, l.column))
                .collect::<Vec<_>>(),
            [(&a, 1, 4), (&b, 0, 3)]
        );
        assert!(locations(&Value::Null, Lookup::Definition).is_empty());
    }

    #[test]
    fn quickinfo_joins_documentation_and_tags() {
        let file = Path::new("/w/a.ts");
        let req = query(5, Query::Hover(1, 2), file);
        assert_eq!(req["command"], "quickinfo");
        assert_eq!(req["arguments"], json!({"file":file,"line":2,"offset":3}));
        let body = json!({"displayString":"const x: number","documentation":" The x. "});
        assert_eq!(
            summary(&body),
            Some(Summary {
                code: "const x: number".into(),
                docs: "The x.".into()
            })
        );
        let body = json!({"displayString":"function f(a: string): void",
            "documentation":[{"text":"Does ","kind":"text"},{"text":"f","kind":"text"}],
            "tags":[{"name":"param","text":[{"text":"a"},{"text":" — the input"}]},
                {"name":"deprecated"},{"name":"returns","text":"nothing"}]});
        assert_eq!(
            summary(&body).unwrap().docs,
            "Does f\n\n@param a — the input\n@deprecated\n@returns nothing"
        );
        let body = json!({"displayString":"","documentation":[],"tags":[{"name":"internal"}]});
        assert_eq!(summary(&body).unwrap().docs, "@internal");
        assert_eq!(
            summary(&json!({"displayString":"","documentation":""})),
            None
        );
        assert_eq!(summary(&Value::Null), None);
    }

    #[test]
    fn failures_report_the_message_text_and_hover_failures_are_empty() {
        let file = Path::new("/w/a.ts");
        let request = |query| Request {
            id: 4,
            query,
            generation: 1,
        };
        let failed = json!({"type":"response","success":false,"message":"No project."});
        let symbols = request(Query::Symbols);
        let Reply::Symbols(4, Err(e)) = reply(symbols, &failed, file) else {
            panic!()
        };
        assert_eq!(format!("{e:#}"), "tsserver: No project.");
        let Reply::Symbols(4, Err(e)) = reply(symbols, &json!({"success":false}), file) else {
            panic!()
        };
        assert_eq!(format!("{e:#}"), "tsserver: request failed");
        let hover = request(Query::Hover(0, 0));
        assert!(matches!(
            reply(hover, &failed, file),
            Reply::Hover(4, Ok(None))
        ));
        let spans = json!([{"file":file,"highlightSpans":[
            {"start":{"line":1,"offset":1},"end":{"line":1,"offset":4}}]}]);
        let ok = json!({"success":true,"body":spans});
        let Reply::Highlights(4, Ok(ranges)) = reply(request(Query::Highlights(0, 0)), &ok, file)
        else {
            panic!()
        };
        assert_eq!(ranges.len(), 1);
    }

    #[test]
    fn native_positions_are_one_based_and_file_scoped() {
        let spans = json!([{"start":{"line":3,"offset":2},"end":{"line":3,"offset":8},"kind":"writtenReference"}]);
        let docs = json!([{"file":"other.ts","highlightSpans":spans},{"file":"file.ts","highlightSpans":spans}]);
        assert_eq!(
            ranges(&docs, Path::new("file.ts")),
            [Range {
                start: (2, 1),
                end: (2, 7),
                write: true,
            }]
        );
        let tree = json!({"childItems":[{"text":"foo","kind":"method","spans":spans,"nameSpan":{"start":{"line":3,"offset":6}}}]});
        assert_eq!(symbols(&tree)[0].column, 5);
    }
}
