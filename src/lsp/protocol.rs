use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

use super::{Location, Lookup, Query, Range, Reply, Request, Summary, Symbol, sorted_locations};
use url::Url;

pub(super) fn initialize(folder: &Value, deno: bool) -> Value {
    let mut params = json!({
        "processId":std::process::id(), "rootUri":folder["uri"], "workspaceFolders":[folder],
        "capabilities":{
            "general":{"positionEncodings":["utf-16"]},
            "workspace":{"workspaceFolders":true, "configuration":true},
            "textDocument":{
                "synchronization":{}, "documentHighlight":{}, "references":{},
                "definition":{"linkSupport":true},
                "hover":{"contentFormat":["markdown", "plaintext"]},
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

/// Checks the initialize response; true when highlights must use references.
pub(super) fn highlight_via_references(message: &Value) -> Result<bool> {
    let caps = &result(message)?["capabilities"];
    ensure!(
        caps["positionEncoding"]
            .as_str()
            .is_none_or(|s| s.eq_ignore_ascii_case("utf-16")),
        "server must support UTF-16"
    );
    let provider = &caps["documentHighlightProvider"];
    let refs = &caps["referencesProvider"];
    Ok(provider.as_bool() == Some(false)
        || (provider.is_null() && (refs.is_object() || refs.as_bool() == Some(true))))
}

pub(super) fn initialized() -> Value {
    json!({"jsonrpc":"2.0", "method":"initialized", "params":{}})
}

pub(super) fn did_open(uri: &str, language: &str, text: &str) -> Value {
    json!({"jsonrpc":"2.0", "method":"textDocument/didOpen", "params":{
        "textDocument":{"uri":uri, "version":1, "languageId":language, "text":text}
    }})
}

pub(super) fn did_close(uri: &str) -> Value {
    json!({"jsonrpc":"2.0", "method":"textDocument/didClose", "params":{
        "textDocument":{"uri":uri}
    }})
}

pub(super) fn cancel(id: u64) -> Value {
    json!({"jsonrpc":"2.0", "method":"$/cancelRequest", "params":{"id":id}})
}

pub(super) fn query(id: u64, query: Query, uri: &str, references: bool) -> Value {
    let mut params = json!({"textDocument":{"uri":uri}});
    if let Some((line, column)) = query.position() {
        params["position"] = json!({"line":line, "character":column});
    }
    let method = match query {
        Query::Symbols => "textDocument/documentSymbol",
        Query::Highlights(..) if !references => "textDocument/documentHighlight",
        Query::Lookup(Lookup::Definition, ..) => "textDocument/definition",
        Query::Hover(..) => "textDocument/hover",
        Query::Highlights(..) | Query::Lookup(Lookup::References, ..) => {
            params["context"] = json!({"includeDeclaration":true});
            "textDocument/references"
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

/// Decodes the response to `request`; None when the server lacks
/// documentHighlight, so highlights must be reissued as references.
pub(super) fn reply(
    request: Request,
    message: &Value,
    uri: &str,
    references: bool,
) -> Option<Reply> {
    let id = request.id;
    let response = result(message);
    Some(match request.query {
        Query::Highlights(..) if !references && unsupported(message) => return None,
        Query::Highlights(..) => {
            Reply::Highlights(id, response.map(|raw| ranges(raw, uri, references)))
        }
        Query::Symbols => Reply::Symbols(id, response.map(|raw| symbols(raw, uri))),
        Query::Lookup(..) => Reply::Locations(id, response.map(locations)),
        Query::Hover(..) => Reply::Hover(id, response.map(hover)),
    })
}

fn result(message: &Value) -> Result<&Value> {
    if let Some(error) = message.get("error") {
        bail!("{}", error["message"].as_str().unwrap_or("request failed"));
    }
    message.get("result").context("response missing result")
}

fn unsupported(message: &Value) -> bool {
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

fn locations(raw: &Value) -> Vec<Location> {
    let items = match raw {
        Value::Null => return Vec::new(),
        Value::Array(items) => items.as_slice(),
        item => std::slice::from_ref(item),
    };
    sorted_locations(items.iter().filter_map(|item| {
        let (uri, range) = if let Some(target) = item.get("targetUri") {
            let range = if position(&item["targetSelectionRange"]["start"]).is_some() {
                &item["targetSelectionRange"]
            } else {
                &item["targetRange"]
            };
            (target, range)
        } else {
            (&item["uri"], &item["range"])
        };
        let (line, column) = position(&range["start"])?;
        let end = position(&range["end"]);
        let url = Url::parse(uri.as_str()?).ok()?;
        if url.scheme() != "file" {
            return None;
        }
        let path = url.to_file_path().ok()?;
        Some(Location {
            path,
            line,
            column,
            end,
        })
    }))
}

/// Whether a reported URI names the same file as `uri`: servers may escape
/// other characters (`[`, `+`, `@`) than we do.
fn same_file(reported: &Value, uri: &str) -> bool {
    let path = |uri: &str| Url::parse(uri).ok()?.to_file_path().ok();
    reported.as_str().is_some_and(|reported| {
        reported == uri || path(reported).is_some_and(|file| path(uri) == Some(file))
    })
}

fn ranges(raw: &Value, uri: &str, references: bool) -> Vec<Range> {
    raw.as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| {
            // documentHighlight is local by definition. Locations, in contrast,
            // must explicitly identify this document; never assume a missing URI.
            if (references || item.get("uri").is_some()) && !same_file(&item["uri"], uri) {
                return None;
            }
            let range = &item["range"];
            let start = position(&range["start"])?;
            let end = position(&range["end"])?;
            // DocumentHighlightKind.Write; references carry no kind.
            let write = item["kind"] == 3;
            (start < end).then_some(Range { start, end, write })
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
    if location.get("uri").is_some() && !same_file(&location["uri"], uri) {
        return None;
    }
    let (line, column) = position(&location["range"]["start"])
        .or_else(|| position(&item["selectionRange"]["start"]))
        .or_else(|| position(&item["range"]["start"]))?;
    Some(Symbol {
        name: name.into(),
        kind,
        line,
        column,
    })
}

fn symbols(raw: &Value, uri: &str) -> Vec<Symbol> {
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

/// Code blocks, without the blank lines around them, one per line.
fn append_code(out: &mut Summary, block: &str) {
    append(
        &mut out.code,
        block.trim_start_matches('\n').trim_end(),
        "\n",
    );
}

fn append(target: &mut String, text: &str, separator: &str) {
    if text.is_empty() {
        return;
    }
    if !target.is_empty() {
        target.push_str(separator);
    }
    target.push_str(text);
}

fn is_rule(line: &str) -> bool {
    let mut marks = line.chars().filter(|c| !c.is_whitespace());
    let Some(first @ ('-' | '*' | '_')) = marks.next() else {
        return false;
    };
    let mut count = 1;
    marks.all(|c| {
        count += 1;
        c == first
    }) && count >= 3
}

/// Fenced blocks become code; everything else, minus rules, becomes docs.
fn markdown(text: &str, out: &mut Summary) {
    fn blank(docs: &mut String) {
        if !docs.is_empty() && !docs.ends_with("\n\n") {
            docs.push('\n');
        }
    }
    let mut docs = String::new();
    // The closing fence must use the same character, at least as many times.
    let mut fence: Option<(char, usize, String)> = None;
    for line in text.lines() {
        let trimmed = line.trim();
        let marker = trimmed
            .chars()
            .next()
            .filter(|c| matches!(c, '`' | '~'))
            .map(|c| (c, trimmed.chars().take_while(|&x| x == c).count()))
            .filter(|&(_, n)| n >= 3);
        if let Some((mark, size, block)) = &mut fence {
            if marker.is_some_and(|(c, n)| {
                c == *mark && n >= *size && trimmed.trim_start_matches(c).is_empty()
            }) {
                append_code(out, block);
                fence = None;
                blank(&mut docs);
            } else {
                block.push_str(line);
                block.push('\n');
            }
            continue;
        }
        if let Some((mark, size)) = marker {
            fence = Some((mark, size, String::new()));
            blank(&mut docs);
        } else if trimmed.is_empty() || is_rule(trimmed) {
            blank(&mut docs);
        } else {
            docs.push_str(line.trim_end());
            docs.push('\n');
        }
    }
    if let Some((_, _, block)) = fence {
        append_code(out, &block);
    }
    append(&mut out.docs, docs.trim(), "\n\n");
}

fn marked(item: &Value, out: &mut Summary) {
    match item {
        Value::String(text) => markdown(text, out),
        Value::Object(_) => {
            let value = item["value"].as_str().unwrap_or_default();
            match item["kind"].as_str() {
                Some("markdown") => markdown(value, out),
                Some(_) => append(&mut out.docs, value.trim(), "\n\n"),
                // MarkedString {language, value} is always code.
                None => append_code(out, value),
            }
        }
        _ => {}
    }
}

fn hover(raw: &Value) -> Option<Summary> {
    let mut summary = Summary::default();
    match &raw["contents"] {
        Value::Array(items) => items.iter().for_each(|item| marked(item, &mut summary)),
        item => marked(item, &mut summary),
    }
    (!summary.code.is_empty() || !summary.docs.is_empty()).then_some(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hover_splits_markdown_fences_from_docs() {
        let req = query(4, Query::Hover(2, 5), "file:///x", false);
        assert_eq!(req["method"], "textDocument/hover");
        assert_eq!(req["params"]["position"], json!({"line":2,"character":5}));
        let markup = json!({"contents":{"kind":"markdown",
            "value":"```typescript\nfunction foo(a: number): string\n```\n---\n\nConverts **a**.\n\n\n*@param* `a` — input\n"}});
        assert_eq!(
            hover(&markup),
            Some(Summary {
                code: "function foo(a: number): string".into(),
                docs: "Converts **a**.\n\n*@param* `a` — input".into(),
            })
        );
        let plain = json!({"contents":{"kind":"plaintext","value":"  let x: i32\n"}});
        assert_eq!(
            hover(&plain),
            Some(Summary {
                code: String::new(),
                docs: "let x: i32".into()
            })
        );
        let object = json!({"contents":{"language":"rust","value":"fn main()"}});
        assert_eq!(hover(&object).unwrap().code, "fn main()");
        let mixed = json!({"contents":[{"language":"go","value":"func A()"},
            "Docs one.\n```go\nfunc B()\n```\nDocs two.", "", {"language":"go","value":""}]});
        assert_eq!(
            hover(&mixed),
            Some(Summary {
                code: "func A()\nfunc B()".into(),
                docs: "Docs one.\n\nDocs two.".into(),
            })
        );
        assert_eq!(hover(&Value::Null), None);
        assert_eq!(hover(&json!({"contents":[]})), None);
        assert_eq!(hover(&json!({"contents":""})), None);
        assert_eq!(
            hover(&json!({"contents":{"kind":"markdown","value":"\n---\n"}})),
            None
        );
    }

    #[test]
    fn unsupported_highlights_fall_back_once_and_errors_are_unprefixed() {
        let request = |query| Request {
            id: 7,
            query,
            generation: 1,
        };
        let missing = json!({"id":2, "error":{"code":-32601, "message":"Unhandled method"}});
        let highlights = request(Query::Highlights(0, 0));
        assert!(reply(highlights, &missing, "file:///x", false).is_none());
        let Some(Reply::Highlights(7, Err(e))) = reply(highlights, &missing, "file:///x", true)
        else {
            panic!()
        };
        assert_eq!(format!("{e:#}"), "Unhandled method");
        let Some(Reply::Hover(7, Err(e))) = reply(request(Query::Hover(0, 0)), &missing, "", false)
        else {
            panic!()
        };
        assert_eq!(format!("{e:#}"), "Unhandled method");
    }

    #[test]
    fn explicit_lookup_is_independent_of_highlight_fallback() {
        let def = query(
            2,
            Query::Lookup(Lookup::Definition, 0, 4),
            "file:///x",
            true,
        );
        assert_eq!(def["method"], "textDocument/definition");
        assert_eq!(def["params"]["position"], json!({"line":0,"character":4}));
        let refs = query(
            3,
            Query::Lookup(Lookup::References, 0, 4),
            "file:///x",
            false,
        );
        assert_eq!(refs["method"], "textDocument/references");
        assert_eq!(refs["params"]["context"]["includeDeclaration"], true);
    }

    #[test]
    fn locations_decode_links_and_sort_unique_file_positions() {
        let root = std::env::current_dir().unwrap();
        let a = root.join("a #1.rs");
        let b = root.join("b.rs");
        let uri = |path| Url::from_file_path(path).unwrap().to_string();
        let range = json!({"start":{"line":2,"character":4}});
        let direct = json!({"uri":uri(&b), "range":range});
        let link = json!({"targetUri":uri(&a), "targetRange":range,
            "targetSelectionRange":{"start":{"line":3,"character":7}}});
        assert!(locations(&Value::Null).is_empty());
        assert_eq!(locations(&direct)[0].path, b);
        assert_eq!(locations(&link)[0].column, 7);
        // The selection range's end is kept for emphasis; a missing one stays unknown.
        let ranged = json!({"uri":uri(&b), "range":{"start":{"line":2,"character":4},
            "end":{"line":2,"character":10}}});
        assert_eq!(locations(&ranged)[0].end, Some((2, 10)));
        assert_eq!(locations(&link)[0].end, None);
        let items = json!([direct, link, {"targetUri":uri(&a), "targetRange":range},
            {"uri":uri(&a), "range":range}, {"uri":"untitled:foo", "range":range},
            {"uri":uri(&b)}, {"uri":uri(&a), "range":{"start":{"line":2,"character":1}}}]);
        let got = locations(&items);
        assert_eq!(
            got.iter()
                .map(|l| (&l.path, l.line, l.column))
                .collect::<Vec<_>>(),
            [(&a, 2, 1), (&a, 2, 4), (&a, 3, 7), (&b, 2, 4)]
        );
    }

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
                end: (0, 9),
                write: false,
            }]
        );
    }

    #[test]
    fn document_highlights_mark_write_access() {
        let range = |character| json!({"start":{"line":0,"character":character}, "end":{"line":0,"character":character + 1}});
        let items = json!([
            {"range":range(0), "kind":1},
            {"range":range(2), "kind":2},
            {"range":range(4), "kind":3},
            {"range":range(6)}
        ]);
        let writes: Vec<_> = ranges(&items, "file:///x", false)
            .iter()
            .map(|r| r.write)
            .collect();
        assert_eq!(writes, [false, false, true, false]);
    }

    #[cfg(unix)]
    #[test]
    fn uris_match_however_the_server_escapes_them() {
        let range = json!({"start":{"line":1,"character":0},"end":{"line":1,"character":2}});
        let item = |uri: &str| json!([{"uri":uri, "range":range}]);
        let uri = "file:///r/[slug]/+page.ts";
        for (reported, hits) in [
            (uri, 1),
            ("file:///r/%5Bslug%5D/%2Bpage.ts", 1),
            ("file:///r/slug/+page.ts", 0),
        ] {
            assert_eq!(ranges(&item(reported), uri, true).len(), hits, "{reported}");
        }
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
                    kind: "struct",
                    line: 2,
                    column: 4
                },
                Symbol {
                    name: "run".into(),
                    kind: "function",
                    line: 1,
                    column: 3
                },
            ]
        );
    }
}
