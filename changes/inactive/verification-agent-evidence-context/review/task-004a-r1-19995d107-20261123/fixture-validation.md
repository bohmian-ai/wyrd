# Focused fixture lifecycle validation

Candidate: `19995d10769fa08b1fda4aa027dfb5156f5877e0`; comparison base: `08b8c340c4d278359625eecea382fe30f609d76d`.

## Verdict: CONFIRMED, bounded test-resource cleanup defect

Validated proposed finding: `FIND-TASK-004A-3`. Classification: `VIOLATION` of the explicit user correction, with test-only lifecycle impact.

The committed `sdks/wyrd-sdk-python/tests/unit/test_experiment_reads.py:83-86` creates a `ThreadingHTTPServer`, starts its serving thread, yields the URL, and calls only `server.shutdown()` during teardown. It never calls `server_close()` and never enters the server's context manager. The current dirty file uses a context manager and `finally: server.shutdown()`; that correction is excluded from this immutable candidate.

The standard library separates stopping the serving loop from closing the listening socket. In the inspected runtime, `BaseServer.shutdown()` sets the shutdown flag and waits for the loop to finish; `BaseServer.__exit__()` calls `server_close()`; `TCPServer.server_close()` calls `self.socket.close()`. Consequently, the committed fixture relies on object destruction to close its socket rather than explicitly releasing the resource it acquired.

This is required cleanup in this review's scope, rather than an optional formatting preference. The reviewer received the following earlier user instruction from the parent reviewer: “Preference #6 (Write explicit, idiomatic Python using clear types and concrete domain objects. Make setup, actions, and assertions easy to follow. Use fixtures, context managers, and small helpers where they improve readability. Match the surrounding repository’s conventions.) at sdks/wyrd-sdk-python/tests/unit/test_experiment_reads.py:86: server.shutdown() stops the serving loop but leaves the listening socket open. Use ThreadingHTTPServer as a context manager or call server_close() during fixture teardown.” Root `AGENTS.md` also requires completing the requested work; the Python owner rules place Python lifetime behavior in Python. Neither owner document independently specifies this exact socket-cleanup idiom; the explicit user correction supplies that requirement.

The impact is limited to the test fixture. CPython will ordinarily close this socket when the last server/socket reference disappears after generator/thread cleanup. **REJECTED:** any claim that this source proves a permanent leak, production resource exhaustion, or indefinitely open sockets after every normal pytest teardown. Those stronger claims are unnecessary and unsupported. Explicit cleanup remains absent, and normal fixture exhaustion produced an unclosed-socket `ResourceWarning` in the bounded reproduction.

## Evidence

Read the root and Python `AGENTS.md`, the frozen review `subject.md`, committed source through `git show`, and the current uncommitted diff. CodeGraph's current-disk fixture output was not treated as candidate source.

A stdlib-only `mise exec -- python3` check:

1. Started one real `ThreadingHTTPServer`, stopped it with `shutdown()`, joined the serving thread, and asserted its socket descriptor was still nonnegative. Calling `server_close()` then changed the descriptor to `-1`.
2. Extracted only `run_server` with `ast` from the exact candidate source and separately from the dirty file, removed the pytest decorator, and executed each fixture with stdlib globals and `BaseHTTPRequestHandler` as its unused handler. No Wyrd imports, native extension, requests, or full test suite were involved.
3. Exhausted each generator normally under `warnings.catch_warnings`, forced collection, and asserted that the candidate emitted an unclosed-socket `ResourceWarning` while the dirty fixture emitted none.

Observed output:

```text
after shutdown: fd= 3
after server_close: fd= -1
committed normal teardown ResourceWarnings: ["unclosed <socket.socket fd=3, family=2, type=1, proto=0, laddr=('127.0.0.1', 45253)>"]
dirty normal teardown ResourceWarnings: []
bounded checks passed
```

The first attempted invocation used `mise exec -- python`, which was unavailable; rerunning with `python3` passed. No full tests or builds were run.

## Smallest correction and dirty-change closure

Explicitly close the listening socket after stopping the loop, preferably using the existing dirty correction: enter `with ThreadingHTTPServer(...) as server`, keep the thread start and yield, and place `server.shutdown()` in `finally`. The context manager closes the socket on exit; the `finally` also covers exceptional generator unwinding. No new helper, fixture, dependency, public API, or additional abstraction is needed.

**CONFIRMED:** the current dirty change closes this narrowly identified issue by source inspection and the bounded fixture reproduction. It cannot establish closure for candidate `19995d107` until included in a new committed review candidate. Normal pytest test failures already trigger fixture finalization; this report does not claim that every assertion failure skips the candidate's `shutdown()`.

Skipped full SDK tests/builds and unrelated fixture or API discovery. Remaining risk is limited to the committed fixture's implicit resource cleanup and outstanding explicit user correction.
