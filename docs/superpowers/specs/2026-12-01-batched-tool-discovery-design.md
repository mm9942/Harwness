# Batched tool discovery

`tool.discover` searches the tools currently admitted to the calling session.
For independent lookups, send one request with `queries` containing up to six
search strings. Each batch response has an ordered `results` array with one
`query`, `tools`, and `next_cursor` per search. Continue any page with the
single-search `{ "query": "...", "cursor": "..." }` format. Single-search
responses keep their top-level `tools` and `next_cursor` fields. `query` and
`queries` are mutually exclusive.

Discovery includes full tool descriptions and parameter schemas by default.
The response lists up to six distinct full specs in `described_tools`, shared
across the whole request in query and page order. Set `include_descriptions`
to `false` for names and pagination only. The next model round can call a
tool using a schema from discovery. `tool.describe` remains available for an
exact name whose schema is still missing, including after a names-only search.

Schema exposure is local to the turn and subject to current catalog,
activation, and source checks. Tool invocation still goes through the normal
admission and approval checks. The runtime regression exercises an admitted
stdio MCP tool from batch discovery to direct invocation and checks that
discovery and history replay leave the remote invocation count untouched.
