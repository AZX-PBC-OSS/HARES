#![allow(dead_code)]

use hares_input::hpxml::parse_hpxml;

pub(crate) fn parse_vendored_sample(sample: &str) -> hares_input::Building {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../vendors/OCHRE/test/OS-HPXML Sample Files")
        .join(sample);
    parse_hpxml(&path).unwrap_or_else(|e| panic!("{sample} should parse: {e:?}"))
}

pub(crate) fn parse_edited_sample(
    sample: &str,
    edit: impl FnOnce(String) -> String,
) -> hares_input::Building {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../vendors/OCHRE/test/OS-HPXML Sample Files")
        .join(sample);
    let xml = edit(std::fs::read_to_string(&path).expect("sample readable"));
    hares_input::hpxml::parse_hpxml_str(&xml).unwrap_or_else(|e| panic!("{sample}: {e:?}"))
}
