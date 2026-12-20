#![no_main]
use libfuzzer_sys::fuzz_target;
use std::io::Cursor;

fuzz_target!(|data: &[u8]| {
    if let Ok(text) = std::str::from_utf8(data) {
        let server = codearch::mcp::Server::auto(None, None);
        let mut out = Vec::new();
        server.serve(Cursor::new(text.as_bytes()), &mut out);
    }
});
