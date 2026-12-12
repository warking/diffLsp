//! The npm TypeScript SDK speaks tsserver, not JSON-RPC. Input is one JSON
//! request per line. Responses use the same Content-Length framing as LSP.
use super::{Location, Lookup, Query, Range, Summary, Symbol, sorted_locations};
use serde_json::{Value, json};
use std::{borrow::Cow, path::Path};

pub(super) fn query(id: u64, query: Query, file: &Path) -> Value {
    let (command, arguments) = match query {
        Query::Symbols => ("navtree", json!({"file":file})),
        Query::Highlights(line, column) => (
            "documentHighlights",
            json!({"file":file,"filesToSearch":[file],"line":line+1,"offset":column+1}),
        ),
        Query::Hover(line, column) => (
            "quickinfo",
            json!({"file":file,"line":line+1,"offset":column+1}),
        ),
        Query::Lookup(kind, line, column) => {
            let command = match kind {
                Lookup::Definition => "definition",
                Lookup::References => "references",
            };
            (
                command,
                json!({"file":file,"line":line+1,"offset":column+1}),
            )
        }
    };
    json!({"seq":id,"type":"request","command":command,"arguments":arguments})
}

fn position(pos: &Value) -> Option<(usize, usize)> {
    let index = |key: &str| usize::try_from(pos[key].as_u64()?).ok()?.checked_sub(1);
    Some((index("line")?, index("offset")?))
}

pub(super) fn locations(body: &Value, kind: Lookup) -> Vec<Location> {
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
        })
    }))
}

pub(super) fn ranges(body: &Value, file: &Path) -> Vec<Range> {
    body.as_array()
        .into_iter()
        .flatten()
        .filter(|doc| doc["file"].as_str().map(Path::new) == Some(file))
        .flat_map(|doc| doc["highlightSpans"].as_array().into_iter().flatten())
        .filter_map(|span| {
            let start = position(&span["start"])?;
            let end = position(&span["end"])?;
            (start < end).then_some(Range { start, end })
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

pub(super) fn summary(body: &Value) -> Option<Summary> {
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

pub(super) fn symbols(tree: &Value) -> Vec<Symbol> {
    fn visit(node: &Value, out: &mut Vec<Symbol>) {
        if let Some(
            kind @ ("class" | "method" | "constructor" | "enum" | "interface" | "function"
            | "local function"),
        ) = node["kind"].as_str()
            && let Some(name) = node["text"].as_str()
            && let Some((line, column)) = position(&node["nameSpan"]["start"])
                .or_else(|| position(&node["spans"][0]["start"]))
        {
            out.push(Symbol {
                name: name.into(),
                kind: kind.into(),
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
    fn native_positions_are_one_based_and_file_scoped() {
        let spans = json!([{"start":{"line":3,"offset":2},"end":{"line":3,"offset":8}}]);
        let docs = json!([{"file":"other.ts","highlightSpans":spans},{"file":"file.ts","highlightSpans":spans}]);
        assert_eq!(
            ranges(&docs, Path::new("file.ts")),
            [Range {
                start: (2, 1),
                end: (2, 7)
            }]
        );
        let tree = json!({"childItems":[{"text":"foo","kind":"method","spans":spans,"nameSpan":{"start":{"line":3,"offset":6}}}]});
        assert_eq!(symbols(&tree)[0].column, 5);
    }
}
