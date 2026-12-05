//! Kotlin binding generator (`--features bindgen`), run by the Android build:
//! `uniffi-bindgen generate --library <libarchdesk_mobile.so> --language kotlin --out-dir <dir>`.
fn main() {
    uniffi::uniffi_bindgen_main()
}
