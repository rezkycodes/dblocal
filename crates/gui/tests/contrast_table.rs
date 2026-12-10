//! Prints the measured contrast table from the real theme files, and fails if
//! any rendered pair is below WCAG AA. `cargo test -p localith-gui --test
//! contrast_table -- --nocapture` shows the numbers the final report quotes.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
#[test]
fn theme_contrast_table_is_aa_and_printable() {
    match localith_gui::verify_theme_contrast() {
        Ok(table) => {
            println!("\n{table}");
            assert!(table.contains("Localith Dark"));
            assert!(table.contains("Localith Light"));
        }
        Err(failures) => panic!("contrast failures:\n{failures}"),
    }
}
