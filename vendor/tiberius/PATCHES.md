Fork of `tiberius` 0.13.0.

## INFO messages and row counts in query streams

The browser SQL client (`warpgate-web-sql`) shows what SSMS's Messages tab shows: `PRINT` and
`RAISERROR` output, every error of a batch, and "(n rows affected)". Upstream parses INFO tokens
and DONE row counts but never hands them to callers (its own `TODO(surface)` notes).

The fork adds `Client::simple_query_with_messages()` and the opt-in `QueryStream::with_messages()`
behind it. (`simple_query` skips everything before the first result set, which would drop a leading
INSERT's row count, PRINT output, and turn a first-statement error into a failed call.) With it, the stream also yields
`QueryItem::Message(QueryMessage)` for every INFO and ERROR token and `QueryItem::Done(rows)` for
every DONE/DONEPROC/DONEINPROC token that has the `DONE_COUNT` bit, in server order. Without it,
behaviour is unchanged. The existing `QueryItem` matches in the crate get wildcard arms, and
`TokenDone::has_count` is added. `warpgate.patch` reproduces the source change.

`Cargo.toml` is the published one plus `warnings = { level = "allow", priority = 1 }` under
`[lints.rust]`, so this vendored path dependency's warnings don't surface in Warpgate's builds.
That is not in `warpgate.patch`; re-apply it by hand on re-vendor. Upstream's `Cargo.lock`, flake,
`docker-compose.yml` and `rust-toolchain` were dropped.

## Cancelling a query (`Client::cancel_query`) left the connection desynced

After an Attention, SQL Server can first end the cancelled request's own response (a DONE with
the error bit) and only then acknowledge the Attention, in a message of its own. Upstream's
`flush_done_attention` stopped at the end of the first message with "Never got a DONE token
acknowledging the Attention signal", which left the acknowledgement on the wire for the next
query to misread (a following `SELECT 1` returned no rows). `cancel_request` now reads on across
message ends until the acknowledgement, and ignores the cancelled request's own errors. Test:
`cancel_request_reads_past_the_cancelled_requests_message`. Worth sending upstream.

The `docker/certs` test fixtures are kept so the crate's own unit tests run
(`cargo test --lib --no-default-features --features tds80,rustls,time` in this directory).
