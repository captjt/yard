//! The checked-in `openapi.json` must be what the types generate. When a change to the types
//! changes the API, regenerate it and commit it with the change:
//!
//! ```sh
//! UPDATE_OPENAPI=1 cargo test -p yard-types --test openapi
//! ```

use std::path::Path;

#[test]
fn openapi_json_is_what_the_types_generate() {
    let generated = serde_json::to_string_pretty(&yard_types::api::openapi()).expect("the document is JSON") + "\n";
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("openapi.json");
    if std::env::var_os("UPDATE_OPENAPI").is_some() {
        std::fs::write(&path, &generated).expect("write openapi.json");
        return;
    }
    let checked_in = std::fs::read_to_string(&path).unwrap_or_default();
    assert!(
        checked_in == generated,
        "crates/yard-types/openapi.json is out of date with the types. Regenerate it with\n\n    UPDATE_OPENAPI=1 cargo test -p yard-types --test openapi\n\nand commit it."
    );
}
