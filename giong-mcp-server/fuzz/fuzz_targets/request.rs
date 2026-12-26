//! Any bytes as one request to an MCP server with a tool: the answer is one
//! the server means to send, and no request that names another machine gets
//! through (see `giong-mcp-server/src/fuzzing.rs`).
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    giong_mcp_server::fuzzing::check_request(data);
});
