# Mimir changes to rmcp 3.5.0

This directory contains the official [rmcp 3.5.0 release](https://crates.io/crates/rmcp/3.5.0) with a focused MCP header patch. The package version, dependencies, and public APIs retain their upstream definitions.

The original [published crate archive](https://crates.io/api/v1/crates/rmcp/3.5.0/download) has SHA-256 `fae7019994ae0fe4ada40b732f798f3ff26f0f04facb1477f1bf37eb4f18a2d3`, matching the crates.io checksum. Its `.cargo_vcs_info.json` identifies upstream commit `0cde3c5cf3e6aff0cc852ce6045f107e95991f48` and repository path `crates/rmcp`. The release requires Rust 1.88.

The crate declares Apache-2.0. [LICENSE](LICENSE) is copied from the exact [rmcp-v3.5.0 tag](https://github.com/modelcontextprotocol/rust-sdk/blob/rmcp-v3.5.0/LICENSE) and preserves the upstream licensing transition and MIT exceptions.

The two changed source files implement the [2026-07-28 Streamable HTTP header requirements](https://modelcontextprotocol.io/specification/2026-07-28/basic/transports/streamable-http#custom-headers-from-tool-parameters):

- `src/transport/common/mcp_headers.rs` accepts nested `x-mcp-header` annotations reached through `properties` keys and reads the argument at that exact path. It rejects annotations through arrays, composition, conditionals, and `$ref`, invalid header names, and duplicate names ignoring case. Missing and null arguments omit their headers. Present arguments must match the declared string, boolean, or integer type; integers must stay within ±9,007,199,254,740,991.
- `src/transport/streamable_http_client.rs` checks annotated arguments before starting a tool-call POST. Invalid values produce a local transport error without transmitting the request.

`backend/tests/mcp_transport.rs` exercises nested header promotion, Unicode encoding, optional arguments, integer bounds, and transport lifecycle over real HTTP. Focused unit cases remain beside the SDK header helpers. The normal workspace excludes this dependency's upstream test matrix.

The local patch can be removed when a stable upstream release passes these same regressions. The remaining SDK source and packaged tests retain the published release contents.
