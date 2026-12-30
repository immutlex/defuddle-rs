# MCP

`defuddle-rs` now ships a local MCP server binary:

- Binary: `defuddle-mcp`
- Default transport: `stdio`
- Optional transport: streamable HTTP

## Tools

- `parse_html`
- `fetch_and_parse_url`
- `extract_metadata`
- `extract_markdown`
- `fetch_url_markdown`
- `fetch_and_save_markdown`
- `search_saved`

`search_saved` searches Markdown recursively under the same workspace root as
`fetch_and_save_markdown` (`--workspace-root DIR` or `DEFUDDLE_WORKSPACE_ROOT`).
Pass `{"query":"example domain","limit":10}`; `limit` is required and at least 1.
The response contains a `results` array of ranked `{path, title, snippet}`
objects and `total_matches`; when there are more matches than `limit`, `notice`
says how to get the rest. A `snippet` is at most 240 characters; `path` names the
whole document. Paths are workspace-relative. Search skips symlinks. Files longer
than `--max-body-bytes` are not searched and are listed in
`over_max_body_bytes`. No matches returns an empty `results` array.

`--max-body-bytes` (one fetched body or saved file held in memory),
`--max-redirects` and `--max-message-bytes` (one incoming MCP message held in
memory), and `--kept-outcomes` and `--kept-outcome-bytes` of a sessionful HTTP
server (below), come from `defuddle-limits.toml` in the folder of the program; a
flag overrides the file, so the flags in the examples below may be left out. No number
is compiled in. The file is opened for a value no flag gives; then a missing
file, a missing or unknown key and 0 are each refused by name before anything
starts, so copy the file with the program. The HTTP
listening line shows each value and whether it came from the file or the
operator. `--max-sessions` depends on the site and stays required. A longer
message ends a stdio session with an error; over HTTP it is answered 413.

## Build

```bash
cargo build --release --bin defuddle-mcp
```

Or from the workspace helper script:

```bash
npm run build:mcp:release
```

## Stdio

Run the MCP server over stdio:

```bash
target/release/defuddle-mcp stdio --max-body-bytes 4194304 --max-redirects 5 --max-message-bytes 8388608
```

You can also spell the mode explicitly:

```bash
target/release/defuddle-mcp stdio --max-body-bytes 4194304 --max-redirects 5 --max-message-bytes 8388608
```

### Example MCP config

```json
{
  "mcpServers": {
    "defuddle": {
      "command": "/absolute/path/to/defuddle-rs/target/release/defuddle-mcp",
      "args": ["stdio", "--max-body-bytes", "4194304", "--max-redirects", "5", "--max-message-bytes", "8388608"],
      "cwd": "/absolute/path/to/defuddle-rs"
    }
  }
}
```

## Streamable HTTP

Run the MCP server over streamable HTTP:

```bash
target/release/defuddle-mcp http --bind 127.0.0.1:8080 --path /mcp --max-sessions 128 --max-body-bytes 4194304 --max-redirects 5 --max-message-bytes 8388608
```

For stateless JSON responses instead of SSE framing:

```bash
target/release/defuddle-mcp http --bind 127.0.0.1:8080 --path /mcp --stateless --json-response --max-body-bytes 4194304 --max-redirects 5 --max-message-bytes 8388608
```

### HTTP endpoint

- Default bind: `127.0.0.1:8080`
- Default path: `/mcp`

Example URL:

```text
http://127.0.0.1:8080/mcp
```

### Session lifetime

No duration ends a session or a request. A session ends:

- on the client's `DELETE`;
- when its event stream (`GET`) ends together with its last connection. A client
  whose stream has ended and that goes on posting, like one that only posts,
  keeps its session between connections. A session is not ended this way while a
  call of it runs; a call runs until its tool is over, whether or not its client
  is there. A stream resumed with `Last-Event-ID`
  is the event stream again when the ID names no request; the resumed answer of
  one `POST` is not. Until a listening `GET`'s stream is recorded the session
  counts as running, and recording it forgets an earlier cut. A `GET` whose
  client goes or that is answered with an error before then is a cut only if the
  client's stream was open, or cut with nothing sent since. A client that never
  listened keeps its session whatever its `GET` is answered. An old stream's end
  marks no cut while another stream of the session is open;
- to make room. `--max-sessions` is how many are kept; it has no default, and
  without `--stateless` the server does not start without it.

When that many are held and a new client comes, one session is ended: the one
longest without a connection; if every one has a connection, the one whose
listening stream was cut longest ago and that has sent nothing since (a proxy can
keep its connection open for a client that is gone). A session with a running
request, or whose answer to a request has not been handed to its connection, is
never ended for room. A session that is listening, or that never listened and has
a connection, is not ended either. When there is none to end, the new client is
refused with `503`. No clock ends a session: the order of events decides.

### A write's outcome

A client that did not have the answer to a write (a call of a listed tool not
marked read-only, under a string or number id) reads it with
`POST <path>/outcome` (by default `/mcp/outcome`),
`Content-Type: application/json` and the body
`{"sessionId": "<Mcp-Session-Id>", "requestId": <the call's JSON-RPC id>}`.
Like the MCP endpoint it asks for no sign-in: the session ID is what only its
client knows. It is checked as the MCP endpoint is: the `Host` names, the
`Origin` names where the server sets any (one that names no port takes any port),
and the body limit; its `Content-Type` is checked too. It works after the session has
ended, and a read of a write that still runs is answered when the write ends.

| Status | Meaning |
|---|---|
| `200` `{"state":"ended","error":…,"answer":…}` | The JSON-RPC response or error. |
| `200` `{"state":"ended","error":…,"message":…}` | It ended and no answer is kept: it was too large, or the tool stopped without one and what it did before is not known. |
| `200` `{"state":"refused","error":true,…}` | It was refused before its tool ran. |
| `400` | The body names no session id with a string or number request id, or there is no readable `Host`. |
| `403` | The `Host` or `Origin` is not allowed. |
| `404` `{"state":"not kept",…}` | No outcome is kept under this id. This does not say that nothing was written. |
| `413` | The body is longer than `--max-message-bytes`. |
| `415` | The `Content-Type` is not `application/json`. |

A request id names the newest call made under it, a refused one included. While
a call runs, a second one under its id is refused with `409`; a request id longer
than `kept_outcome_bytes` is refused with `400`. Neither reaches a tool.

Outcomes are held in memory; the store that keeps them logs nothing. At most
`kept_outcomes` (`--kept-outcomes`) are kept; then a refused write's makes way
before an ended one's, and after that the oldest outcome of the session that
holds the most. An answer is kept up to
`kept_outcome_bytes` (`--kept-outcome-bytes`). After a restart none is kept. A
stateless server keeps none.

An ended session answers `404 Not Found`, and the client initializes again.

An embedder that serves its own transport implements `ClientSocket::keep_alive`
for it. A transport over TCP, such as TLS, passes the call on to its socket.

## Notes

- `fetch_and_parse_url` is native/server-side, so it is not blocked by browser CORS.
- `extract_metadata` uses the lightweight metadata extractor directly and does not run the full content-cleaning pipeline.
- `extract_markdown` returns markdown plus lightweight metadata without returning cleaned HTML.
