#![no_main]
use libfuzzer_sys::fuzz_target;
use std::io::Cursor;

fuzz_target!(|data: &[u8]| {
    if let Ok(raw_uri) = std::str::from_utf8(data) {
        let server = codearch::mcp::Server::auto(None, None);
        let req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "rootUri": raw_uri,
                "capabilities": {}
            }
        });
        let mut out = Vec::new();
        server.serve(Cursor::new(format!("{req}\n").into_bytes()), &mut out);
    }
});
