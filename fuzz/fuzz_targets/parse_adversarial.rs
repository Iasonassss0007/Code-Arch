#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if data.len() < 2 {
        return;
    }
    let langs = [
        codearch::types::Language::Ts,
        codearch::types::Language::Tsx,
        codearch::types::Language::Js,
        codearch::types::Language::Jsx,
        codearch::types::Language::Python,
        codearch::types::Language::Vue,
        codearch::types::Language::Svelte,
        codearch::types::Language::Go,
        codearch::types::Language::Rust,
    ];
    let lang = langs[usize::from(data[0]) % langs.len()];
    if let Ok(src) = std::str::from_utf8(&data[1..]) {
        let mut parsers = codearch::parse::Parsers::new();
        let _ = codearch::parse::parse_one(&mut parsers, 0, lang, src);
    }
});
