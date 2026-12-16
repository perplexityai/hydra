## JavaScript execution

Run JavaScript code to orchestrate and compose tool calls.

- Evaluates JavaScript as a module in a fresh QuickJS sandbox. Supports top-level `await`, standard JavaScript built-ins, `setTimeout`, and `clearTimeout`. Imports, `require`, and Node.js APIs such as `fs`, `process`, and `Buffer` are unavailable; use nested tools for files, commands, and network access. JavaScript variables do not persist between calls; save data you need later with `tools.write` and load it with `tools.read`.
- Nested tools are available on the global `tools` object, with names exposed as normalized JavaScript identifiers. Only tools declared below or listed in `ALL_TOOLS` are available, including built-in tools listed there. Tools omitted from both, plus `exec` and `exec_wait`, must be invoked as top-level calls. Use interfaces already shown directly; no discovery or setup call is needed.
- Nested methods accept a string or object as declared and return promises resolving to their tool results.
- Use top-level `await`, not top-level `return`. Await work that must complete: the cell ends when module evaluation finishes, even if other asynchronous work remains.
- `exec` waits up to 10 seconds by default. If it reports a running cell, execution continues. Call `exec_wait` with its `cell_id` to wait without restarting or replaying it.

### Global helpers

- `text(value: unknown): void`: Appends a text block. Strings are emitted directly; other values are normalized to JSON-compatible data and JSON-serialized.
- `image(dataUrl: string): void`: Appends an image block from one nonempty inline base64 image data URL. Invalid input throws a catchable `TypeError`. Pass a URL string, not a result object or image array. HTTP URLs and image-detail arguments are unsupported.
- `ALL_TOOLS`: A read-only array of `{name, description}` entries with generated TypeScript declarations. If a specific needed interface is not already shown, inspect its entry with `text(ALL_TOOLS.find(({name}) => name === "tool_name"))`. Do not list the whole catalog as a routine first step. Every listed tool is immediately callable as `tools[name](args)`; discovery does not load or activate it.
- `ToolError`: Error class used for rejected nested tool calls.

### Output

- `exec` and `exec_wait` return only new `text()` and `image()` blocks since the last yield, in call order and subject to output limits.
- If the script throws, any remaining blocks are returned before the error.
- Only explicit `text()` and `image()` calls produce script output. The final expression is ignored; a script that calls neither helper emits no blocks.

```javascript
42; // No output
```
```javascript
text("hello");
42; // Only "hello" is emitted
```

- Returned objects are not automatically scanned for images. Select text fields and emit image URLs separately; avoid emitting base64 URLs as text:

```javascript
const { image_url, ...fields } = await tools.read({file_path: "chart.png"});
text(fields);
if (image_url) image(image_url);
```
