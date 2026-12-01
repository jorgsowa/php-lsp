# php-lsp-wasm

php-lsp built as a WASI reactor (`wasm32-wasip1`, no threads, no filesystem) for a browser worker or any WASI host. Each release attaches it as `php-lsp.wasm`. PHP's built-in classes and functions are compiled in from phpstorm-stubs.

## ABI

| Export | Purpose |
|---|---|
| `php_lsp_alloc(len) -> ptr` | Allocates `len` bytes for a message |
| `php_lsp_free(ptr, len)` | Frees a message buffer, or a response with `len = 4 + length` |
| `php_lsp_request(ptr, len) -> ptr` | Handles one message, returns the response |

A message is the JSON `{"method": "<LSP method>", "params": <LSP params>}`. The response is `[u32 LE length][JSON]`, where the JSON is `{"result": …}` or `{"error": {"code", "message"}}` with JSON-RPC error codes. Notifications answer `{"result": null}`.

Call `_initialize` once after instantiating. A panic traps the instance; instantiate it again and reopen the documents.

## Methods

- `initialize` returns the server capabilities
- `textDocument/didOpen`, `didChange` (full text only), `didClose`
- `textDocument/completion`, `hover`, `signatureHelp`, `definition`, `documentSymbol`

Only open documents are known: open every file whose classes or functions should resolve.

## Example

```js
const wasi = new WASI({ version: "preview1" });
const { instance } = await WebAssembly.instantiate(bytes, wasi.getImportObject());
wasi.initialize(instance);
const x = instance.exports;

function request(method, params) {
  const input = new TextEncoder().encode(JSON.stringify({ method, params }));
  const ptr = x.php_lsp_alloc(input.length);
  new Uint8Array(x.memory.buffer, ptr, input.length).set(input);
  const out = x.php_lsp_request(ptr, input.length);
  x.php_lsp_free(ptr, input.length);
  const len = new DataView(x.memory.buffer).getUint32(out, true);
  const response = JSON.parse(new TextDecoder().decode(new Uint8Array(x.memory.buffer, out + 4, len)));
  x.php_lsp_free(out, 4 + len);
  return response;
}
```

## Building and testing

```sh
scripts/build-wasm.sh out/
CARGO_TARGET_WASM32_WASIP1_RUNNER=wasmtime cargo test -p php-lsp-wasm --target wasm32-wasip1
```
