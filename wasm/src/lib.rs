//! php-lsp as a WASI reactor: LSP requests in, LSP results out, over linear memory. See README.md.
#![cfg(target_family = "wasm")]
#![allow(unsafe_code)]

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use php_lsp::hover::hover_info_with_lazy_maps;
use php_lsp::{
    CompletionCtx, DocumentStore, ParsedDoc, document_symbols, filtered_completions_at,
    goto_definition,
};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tower_lsp_server::ls_types::{
    CompletionOptions, CompletionParams, DidChangeTextDocumentParams, DidCloseTextDocumentParams,
    DidOpenTextDocumentParams, DocumentSymbolParams, DocumentSymbolResponse, GotoDefinitionParams,
    GotoDefinitionResponse, HoverParams, HoverProviderCapability, InitializeResult, OneOf,
    ServerCapabilities, ServerInfo, SignatureHelpOptions, SignatureHelpParams,
    TextDocumentSyncCapability, TextDocumentSyncKind, Uri,
};

const PARSE_ERROR: i64 = -32700;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
const INTERNAL_ERROR: i64 = -32603;

struct Error {
    code: i64,
    message: String,
}

impl Error {
    fn new(code: i64, message: impl ToString) -> Self {
        Self {
            code,
            message: message.to_string(),
        }
    }
}

#[derive(Deserialize)]
struct Message {
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Default)]
struct Server {
    docs: Arc<DocumentStore>,
    open: HashMap<Uri, String>,
}

/// An open document a request is about
struct Target<'a> {
    docs: &'a Arc<DocumentStore>,
    uri: &'a Uri,
    source: &'a str,
    doc: Arc<ParsedDoc>,
    others: Vec<Uri>,
}

impl Target<'_> {
    fn other_docs(&self) -> Vec<(Uri, Arc<ParsedDoc>)> {
        self.docs.other_docs(self.uri, &self.others)
    }
}

thread_local! {
    static SERVER: RefCell<Server> = RefCell::default();
}

fn params<T: DeserializeOwned>(params: Value) -> Result<T, Error> {
    serde_json::from_value(params).map_err(|err| Error::new(INVALID_PARAMS, err))
}

fn result(value: impl serde::Serialize) -> Result<Value, Error> {
    serde_json::to_value(value).map_err(|err| Error::new(INTERNAL_ERROR, err))
}

fn capabilities() -> ServerCapabilities {
    ServerCapabilities {
        text_document_sync: Some(TextDocumentSyncCapability::Kind(TextDocumentSyncKind::FULL)),
        completion_provider: Some(CompletionOptions {
            trigger_characters: Some(["$", ">", ":", "(", "[", "\\"].map(String::from).to_vec()),
            ..Default::default()
        }),
        hover_provider: Some(HoverProviderCapability::Simple(true)),
        signature_help_provider: Some(SignatureHelpOptions {
            trigger_characters: Some(vec!["(".into(), ",".into()]),
            ..Default::default()
        }),
        definition_provider: Some(OneOf::Left(true)),
        document_symbol_provider: Some(OneOf::Left(true)),
        ..Default::default()
    }
}

impl Server {
    fn dispatch(&mut self, method: &str, p: Value) -> Result<Value, Error> {
        match method {
            "initialize" => result(InitializeResult {
                capabilities: capabilities(),
                server_info: Some(ServerInfo {
                    name: "php-lsp".into(),
                    version: None,
                }),
                ..Default::default()
            }),
            "textDocument/didOpen" => {
                let p: DidOpenTextDocumentParams = params(p)?;
                self.set_text(p.text_document.uri, p.text_document.text);
                Ok(Value::Null)
            }
            "textDocument/didChange" => {
                let p: DidChangeTextDocumentParams = params(p)?;
                let Some(change) = p.content_changes.into_iter().next_back() else {
                    return Ok(Value::Null);
                };
                if !self.open.contains_key(&p.text_document.uri) {
                    return Ok(Value::Null);
                }
                if change.range.is_some() {
                    return Err(Error::new(
                        INVALID_PARAMS,
                        "only full-text changes are supported",
                    ));
                }
                self.set_text(p.text_document.uri, change.text);
                Ok(Value::Null)
            }
            "textDocument/didClose" => {
                let p: DidCloseTextDocumentParams = params(p)?;
                if self.open.remove(&p.text_document.uri).is_some() {
                    self.docs.remove(&p.text_document.uri);
                }
                Ok(Value::Null)
            }
            "textDocument/completion" => {
                let p: CompletionParams = params(p)?;
                let pos = p.text_document_position;
                let trigger = p.context.and_then(|c| c.trigger_character);
                let t = self.target(&pos.text_document.uri)?;
                let other_docs: Vec<_> = t.other_docs().into_iter().map(|(_, d)| d).collect();
                let imports = t.doc.file_imports();
                let analysis = t.docs.cached_analysis_cancellable(t.uri, &|| false);
                let ctx = CompletionCtx {
                    source: Some(t.source),
                    position: Some(pos.position),
                    doc_uri: Some(t.uri),
                    file_imports: Some(&imports),
                    analysis: analysis.as_deref(),
                    session: Some(t.docs),
                    ..Default::default()
                };
                result(filtered_completions_at(
                    &t.doc,
                    &other_docs,
                    trigger.as_deref(),
                    &ctx,
                ))
            }
            "textDocument/hover" => {
                let p: HoverParams = params(p)?;
                let pos = p.text_document_position_params;
                let t = self.target(&pos.text_document.uri)?;
                let analysis = t.docs.cached_analysis_cancellable(t.uri, &|| false);
                result(hover_info_with_lazy_maps(
                    t.source,
                    &t.doc,
                    analysis.as_deref(),
                    pos.position,
                    &t.other_docs(),
                    || t.docs.other_symbol_maps(t.uri, &t.others),
                    Some(t.docs),
                    None,
                ))
            }
            "textDocument/signatureHelp" => {
                let p: SignatureHelpParams = params(p)?;
                let pos = p.text_document_position_params;
                let t = self.target(&pos.text_document.uri)?;
                let analysis = t.docs.cached_analysis_cancellable(t.uri, &|| false);
                let help = t
                    .docs
                    .read_snapshot(|snap| {
                        php_lsp::editing::signature_help::signature_help(
                            t.source,
                            &t.doc,
                            pos.position,
                            analysis.as_deref(),
                            Some(snap.db()),
                        )
                    })
                    .ok()
                    .flatten();
                result(help)
            }
            "textDocument/definition" => {
                let p: GotoDefinitionParams = params(p)?;
                let pos = p.text_document_position_params;
                let t = self.target(&pos.text_document.uri)?;
                let location =
                    goto_definition(t.uri, t.source, &t.doc, &t.other_docs(), pos.position);
                result(location.map(GotoDefinitionResponse::Scalar))
            }
            "textDocument/documentSymbol" => {
                let p: DocumentSymbolParams = params(p)?;
                let t = self.target(&p.text_document.uri)?;
                result(DocumentSymbolResponse::Nested(document_symbols(
                    t.source, &t.doc,
                )))
            }
            _ => Err(Error::new(
                METHOD_NOT_FOUND,
                format!("unsupported method: {method}"),
            )),
        }
    }

    fn set_text(&mut self, uri: Uri, text: String) {
        self.docs.ingest(uri.clone(), &text);
        self.open.insert(uri, text);
    }

    fn target<'a>(&'a self, uri: &'a Uri) -> Result<Target<'a>, Error> {
        let not_open = || {
            Error::new(
                INVALID_PARAMS,
                format!("document not open: {}", uri.as_str()),
            )
        };
        let source = self.open.get(uri).ok_or_else(not_open)?;
        let doc = self.docs.get_doc_salsa(uri).ok_or_else(not_open)?;
        Ok(Target {
            docs: &self.docs,
            uri,
            source,
            doc,
            others: self.open.keys().filter(|u| *u != uri).cloned().collect(),
        })
    }
}

/// The JSON envelope answering one message: `{"result": …}` or `{"error": {"code", "message"}}`
fn respond(message: &[u8]) -> Vec<u8> {
    let outcome = serde_json::from_slice::<Message>(message)
        .map_err(|err| Error::new(PARSE_ERROR, err))
        .and_then(|m| SERVER.with(|s| s.borrow_mut().dispatch(&m.method, m.params)));
    let envelope = match outcome {
        Ok(value) => json!({ "result": value }),
        Err(err) => json!({ "error": { "code": err.code, "message": err.message } }),
    };
    serde_json::to_vec(&envelope).unwrap_or_else(|_| br#"{"result":null}"#.to_vec())
}

#[unsafe(no_mangle)]
pub extern "C" fn php_lsp_alloc(len: usize) -> *mut u8 {
    Box::into_raw(vec![0u8; len].into_boxed_slice()).cast()
}

/// # Safety
/// `ptr` and `len` come from `php_lsp_alloc(len)`, or are a response pointer with `4 + length`; freed once.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn php_lsp_free(ptr: *mut u8, len: usize) {
    drop(unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(ptr, len)) });
}

/// # Safety
/// `ptr` points at `len` initialised bytes from `php_lsp_alloc`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn php_lsp_request(ptr: *const u8, len: usize) -> *mut u8 {
    let json = respond(unsafe { std::slice::from_raw_parts(ptr, len) });
    let mut out = Vec::with_capacity(4 + json.len());
    out.extend_from_slice(&(json.len() as u32).to_le_bytes());
    out.extend_from_slice(&json);
    Box::into_raw(out.into_boxed_slice()).cast()
}

#[cfg(test)]
mod tests {
    use super::*;

    // Tests share the thread-local server, so each uses its own directory and closes what it opens.

    fn call(method: &str, params: Value) -> Value {
        let message = json!({ "method": method, "params": params }).to_string();
        serde_json::from_slice(&respond(message.as_bytes())).expect("json envelope")
    }

    fn ok(method: &str, params: Value) -> Value {
        let envelope = call(method, params);
        assert!(envelope.get("error").is_none(), "{envelope}");
        envelope["result"].clone()
    }

    fn uri(path: &str) -> String {
        format!("file://{path}")
    }

    fn open(path: &str, text: &str) {
        ok(
            "textDocument/didOpen",
            json!({ "textDocument": { "uri": uri(path), "languageId": "php", "version": 1, "text": text } }),
        );
    }

    fn close(path: &str) {
        ok(
            "textDocument/didClose",
            json!({ "textDocument": { "uri": uri(path) } }),
        );
    }

    fn at(path: &str, line: u32, character: u32) -> Value {
        json!({ "textDocument": { "uri": uri(path) }, "position": { "line": line, "character": character } })
    }

    fn complete(path: &str, line: u32, character: u32, trigger: &str) -> Vec<String> {
        let mut p = at(path, line, character);
        p["context"] = json!({ "triggerKind": 2, "triggerCharacter": trigger });
        let mut labels: Vec<String> = ok("textDocument/completion", p)
            .as_array()
            .expect("items")
            .iter()
            .map(|item| item["label"].as_str().unwrap().to_owned())
            .collect();
        labels.sort();
        labels
    }

    #[test]
    fn initialize_advertises_supported_features() {
        let caps = &ok("initialize", json!({ "capabilities": {} }))["capabilities"];
        assert_eq!(caps["textDocumentSync"], 1);
        assert_eq!(caps["hoverProvider"], true);
        assert_eq!(caps["definitionProvider"], true);
    }

    #[test]
    fn completes_members_across_open_files_and_forgets_closed_ones() {
        let account = "<?php\nclass Account {\n    public function deposit(int $amount): void {}\n    public function report(): string { return ''; }\n}\n";
        let main = "<?php\n$a = new Account();\n$a->\n";
        open("/c/Account.php", account);
        open("/c/main.php", main);
        assert_eq!(complete("/c/main.php", 2, 4, ">"), ["deposit", "report"]);

        close("/c/Account.php");
        assert!(complete("/c/main.php", 2, 4, ">").is_empty());

        open("/c/Account.php", account);
        assert_eq!(complete("/c/main.php", 2, 4, ">"), ["deposit", "report"]);

        close("/c/Account.php");
        close("/c/main.php");
    }

    #[test]
    fn completes_built_in_and_static_members() {
        open("/s/date.php", "<?php\n$d = new DateTime();\n$d->\n");
        assert!(complete("/s/date.php", 2, 4, ">").contains(&"format".to_owned()));

        open(
            "/s/Wallet.php",
            "<?php\nclass Wallet {\n    const MAX = 1;\n    public static function open(): Wallet { return new Wallet(); }\n}\n",
        );
        open("/s/main.php", "<?php\nWallet::\n");
        assert_eq!(complete("/s/main.php", 1, 8, ":"), ["MAX", "open"]);

        for path in ["/s/date.php", "/s/Wallet.php", "/s/main.php"] {
            close(path);
        }
    }

    #[test]
    fn did_change_replaces_the_text() {
        open("/d/main.php", "<?php\n");
        ok(
            "textDocument/didChange",
            json!({
                "textDocument": { "uri": uri("/d/main.php"), "version": 2 },
                "contentChanges": [{ "text": "<?php\nclass Ledger { public function post(): void {} }\n$l = new Ledger();\n$l->\n" }],
            }),
        );
        assert_eq!(complete("/d/main.php", 3, 4, ">"), ["post"]);
        close("/d/main.php");
    }

    #[test]
    fn hovers_a_method_of_a_class_in_another_file() {
        open(
            "/h/Bank.php",
            "<?php\nclass Bank {\n    /** Adds money to the account. */\n    public function deposit(int $amount): void {}\n}\n",
        );
        open("/h/main.php", "<?php\n$b = new Bank();\n$b->deposit(1);\n");
        let hover = ok("textDocument/hover", at("/h/main.php", 2, 6)).to_string();
        assert!(hover.contains("deposit(int $amount)"), "{hover}");
        assert!(hover.contains("Adds money"), "{hover}");
        close("/h/Bank.php");
        close("/h/main.php");
    }

    #[test]
    fn helps_with_the_arguments_of_a_built_in_function() {
        open("/g/main.php", "<?php\nstr_replace('a', \n");
        let help = ok("textDocument/signatureHelp", at("/g/main.php", 1, 17));
        assert!(
            help["signatures"][0]["label"]
                .as_str()
                .unwrap()
                .contains("str_replace"),
            "{help}"
        );
        let active = if help["activeParameter"].is_null() {
            &help["signatures"][0]["activeParameter"]
        } else {
            &help["activeParameter"]
        };
        assert_eq!(*active, 1);
        close("/g/main.php");
    }

    #[test]
    fn goes_to_a_definition_in_another_file() {
        open("/n/Vault.php", "<?php\nclass Vault {}\n");
        open("/n/main.php", "<?php\nnew Vault();\n");
        let location = ok("textDocument/definition", at("/n/main.php", 1, 6));
        assert_eq!(location["uri"], uri("/n/Vault.php"));
        assert_eq!(location["range"]["start"]["line"], 1);
        close("/n/Vault.php");
        close("/n/main.php");
    }

    #[test]
    fn lists_document_symbols() {
        open(
            "/y/main.php",
            "<?php\nclass Safe { public function lock(): void {} }\n",
        );
        let symbols = ok(
            "textDocument/documentSymbol",
            json!({ "textDocument": { "uri": uri("/y/main.php") } }),
        );
        assert_eq!(symbols[0]["name"], "Safe");
        assert_eq!(symbols[0]["children"][0]["name"], "lock");
        close("/y/main.php");
    }

    #[test]
    fn reports_errors_instead_of_trapping() {
        let code = |envelope: Value| envelope["error"]["code"].as_i64();
        assert_eq!(
            code(call("textDocument/references", json!({}))),
            Some(METHOD_NOT_FOUND)
        );
        assert_eq!(
            code(call("textDocument/hover", at("/e/never-opened.php", 0, 0))),
            Some(INVALID_PARAMS)
        );
        assert_eq!(
            code(call("textDocument/hover", json!({ "nope": 1 }))),
            Some(INVALID_PARAMS)
        );
        let broken: Value = serde_json::from_slice(&respond(b"{not json")).unwrap();
        assert_eq!(code(broken), Some(PARSE_ERROR));

        open("/e/main.php", "<?php\n");
        let ranged = call(
            "textDocument/didChange",
            json!({
                "textDocument": { "uri": uri("/e/main.php"), "version": 2 },
                "contentChanges": [{ "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 0 } }, "text": "x" }],
            }),
        );
        assert_eq!(code(ranged), Some(INVALID_PARAMS));
        close("/e/main.php");

        ok(
            "textDocument/didChange",
            json!({
                "textDocument": { "uri": uri("/e/unopened.php"), "version": 2 },
                "contentChanges": [{ "text": "<?php\n" }],
            }),
        );
        let unopened = call(
            "textDocument/documentSymbol",
            json!({ "textDocument": { "uri": uri("/e/unopened.php") } }),
        );
        assert_eq!(code(unopened), Some(INVALID_PARAMS));
    }
}
