# Test assertion changes

## Playwright expectations

- OLD: the app-host parity test gave the WASM module 30 seconds to report
  `Ready`.
- NEW: it waits for `Ready`; the test's own limit is the outer emergency
  backstop.
- WHY: readiness is the state the page shows, never an elapsed time.

## MCP sessions

- NEW (no earlier assertion): a session ends when the last connection carrying
  it ends, and lasts while one does.
- WHY: the five-minute idle limit and the sixty-second initialize limit are
  gone, so the connection is what says a client is still there.

## Session lifetime

- OLD: `a_session_ends_when_its_last_connection_ends` required `404` for a
  client that initialized and then posted on separate connections.
- NEW: `a_client_that_only_posts_on_separate_connections_keeps_its_session`
  requires `202` and `200`; a session ends with its last connection only when
  its client opened the event stream.
- WHY: a client that sends `Connection: close` lost its session between two
  requests.
- OLD: `a_session_lasts_while_one_of_its_connections_does` posted only.
- NEW: `a_listening_session_lasts_while_one_of_its_connections_does` opens and
  closes an event stream while another connection stays.

## Browser smoke tests

- OLD: a Playwright test failed after 120 seconds, and so did waiting for the
  static server.
- NEW: neither has a limit; the server is waited for by its own "listening"
  line or its exit, and a server already on the port now fails the run.
- WHY: an elapsed time does not decide whether a test passes.

## Session limit has no default

- OLD: `defuddle-mcp http` started without `--max-sessions` and kept 128.
- NEW: without `--stateless` it refuses to start and names `--max-sessions`;
  with `--stateless` it refuses the flag.
- WHY: a limit has no hidden default.

## The library's HTTP server carries its session limit and connections in its type

WHY: an embedder could serve the router without the connection information, and the limit was then skipped.

- `streamable_http_server_lists_defuddle_tools`. OLD: built `streamable_http_service` and mounted it itself. NEW: serves
  `stateless_http_router`; `streamable_http_service` and `streamable_http_service_with_workspace_root` are gone.

## The server's listener says when a connection ends

WHY: the server learned that a connection had closed only after its socket had, so a request the client sent next could arrive first.

- `streamable_http_server_lists_defuddle_tools`, `an_embedded_server_keeps_to_its_session_limit`.
  OLD: served the server on a tokio listener. NEW: on a `ClientListener` around it.

## The limits file is opened for a value

- `an_unusable_limits_file_is_refused_by_name_before_anything_starts`. OLD: refused also when flags gave every number.
  NEW: refused when one number is left to the file; `flags_for_every_limit_need_no_limits_file` serves without it.
  WHY: a file that decides nothing isn't required.

## Fetch and search limits have no default

WHY: a limit has no hidden default, and nothing is cut or skipped without saying so.

- Every test that starts `defuddle-mcp` or builds a `DefuddleMcpServer`. OLD: a fetch was bounded at 4 MiB decoded,
  16 MiB encoded and 5 redirects. NEW: `--max-body-bytes` / `--max-redirects` (`FetchLimits`) are given.
- `search_saved_lists_and_ranks_confined_markdown_on_inherited_http`. OLD: `limit` was optional (default 10) and 51 was
  refused; files over 1 MiB were skipped silently. NEW: `limit` is required, 0 and a missing `limit` are refused, 51 is
  served, the answer carries `total_matches` and `notice`, and `over_max_body_bytes` names the oversized file.

## `defuddle-mcp` takes a message bound

- `tests/mcp_search_saved_test.rs`, `every_limit_is_required_and_zero_is_refused_by_name`. OLD: two
  flags are named when missing. NEW: three, and `--max-message-bytes 0` is refused. WHY: the
  transport's own input bound was none on stdio and a library default over HTTP.

## Limits come from the file beside the program

- `tests/mcp_search_saved_test.rs`, `every_limit_is_required_and_zero_is_refused_by_name`, now
  `a_zero_flag_is_refused_by_name`. OLD: a server without the three limit flags refused to start and named them.
  NEW: it takes them from `defuddle-limits.toml`; `tests/limits_file_test.rs` covers a missing or unusable file.
  A zero flag is still refused. WHY: the file is the config that sets the numbers; flags override it.

## A resume that carries nothing

- `src/mcp/connection/delivery_tests.rs`, `only_the_answers_own_empty_resume_lets_it_go`, now
  `an_empty_resume_releases_nothing`. OLD: the answer's own empty resume left nothing owed. NEW: the write is
  still owed. WHY: the call was still running. An answer is owed until a stream has carried it, or a cancel.

## A write holds its session only while it runs

- `src/mcp/connection/tests.rs`, `a_write_whose_answer_never_reached_the_client_keeps_its_session`, now
  `a_write_over_without_its_answer_delivered_gives_up_its_place`. OLD: there was no room. NEW: there is. WHY: a client
  that vanished mid-write held its place until a restart; the outcome is kept to be read instead.
- Same file, `a_listening_client_owed_a_write_keeps_its_session`, now
  `a_listening_client_gone_mid_write_loses_its_session_when_the_write_ends`. OLD: the session stayed. NEW: it ends.
  WHY: same.
- Same file, `a_cut_session_that_is_owed_an_answer_makes_no_room`, renamed
  `a_cut_session_whose_answer_is_on_its_way_makes_no_room`. The assertion is the same.
- `src/mcp/connection/delivery_tests.rs`, `an_answer_is_owed_until_a_stream_carries_it`,
  `an_answer_cut_into_single_bytes_is_still_found`, `a_cancelled_call_is_owed_no_more` and
  `an_empty_resume_releases_nothing`, removed. OLD: they asserted what was owed to a client and when a stream delivered
  it. NEW: nothing is owed to a client; `tests/mcp_http_test.rs` reads outcomes by id. WHY: same.


## A write's outcome is read under the MCP checks

- `tests/mcp_http_test.rs`, `outcome` (the helper of the outcome tests). OLD: it sent no `Content-Type`. NEW: it sends
  `application/json`. WHY: the outcome route refuses any other with `415`.
- Same file, `streamable_http_server_lists_defuddle_tools`. OLD: it passed `OutcomeLimits` to
  `stateless_http_router`. NEW: it passes none. WHY: a stateless server keeps no outcome and the router takes none; the
  test did not compile.
- Same file, `a_full_store_drops_the_outcome_kept_longest_and_keeps_no_large_answer`. The assertions are the same: with
  one outcome a session, the one that makes way is still the one kept longest.

## Why an outcome has no answer follows a colon

- `tests/mcp_http_test.rs`, `a_full_store_drops_the_outcome_kept_longest_and_keeps_no_large_answer`. OLD:
  `ended, with an error, answer too large to keep`. NEW: `ended, with an error: answer too large to keep`. WHY: the
  message says how the call ended, then, after a colon, why no answer is kept.
