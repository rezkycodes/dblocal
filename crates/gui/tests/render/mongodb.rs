//! MongoDB-specific renders for the v0.4.0 review: the create dialog with
//! MongoDB selected (its icon, versions, SSPL note) and the greyed no-AVX state,
//! in dark and light at 1280 and the 900 px minimum width.
//!
//! These assert a minimal shape (the panel paints, primary/again text is
//! present) and write named PNGs; the owner inspects the images themselves.

use super::{DOCK, LOGICAL_H, dark_bg, dark_primary, light_bg, light_primary, render_sized};
use localith_gui::app::Workspace;

const WIDE: u32 = 1280;
const NARROW: u32 = 900;

#[test]
fn renders_mongodb_create_dialog_in_both_themes_and_widths() {
    for (dark, theme) in [(true, "dark"), (false, "light")] {
        for (width, width_label) in [(WIDE, "1280"), (NARROW, "900")] {
            let name = format!("mongodb-create-{theme}-{width_label}.png");
            let frame = render_sized(
                dark,
                &name,
                Workspace::preview_create_mongodb,
                width,
                LOGICAL_H,
            );
            let bg = if dark { dark_bg() } else { light_bg() };
            let primary = if dark {
                dark_primary()
            } else {
                light_primary()
            };
            let panel_rect = (160, 60, width.saturating_sub(160), LOGICAL_H - 60);
            let primary_px = frame.count_near(panel_rect, primary, 18);
            let text = frame.count_not_near((DOCK, 120, width - 40, LOGICAL_H - 60), bg, 16);
            eprintln!("MONGODB-CREATE {theme} {width_label}: primary={primary_px} text={text}");
            assert!(
                primary_px > 100,
                "{name}: MongoDB create dialog primary button missing ({primary_px})"
            );
            assert!(
                text > 1000,
                "{name}: MongoDB create dialog is blank ({text})"
            );
        }
    }
}

#[test]
fn renders_mongodb_no_avx_greyed_state_in_both_themes() {
    for (dark, theme) in [(true, "dark"), (false, "light")] {
        for (width, width_label) in [(WIDE, "1280"), (NARROW, "900")] {
            let name = format!("mongodb-no-avx-{theme}-{width_label}.png");
            let frame = render_sized(
                dark,
                &name,
                Workspace::preview_create_mongodb_no_avx,
                width,
                LOGICAL_H,
            );
            let bg = if dark { dark_bg() } else { light_bg() };
            // The greyed card still paints text (the reason) but the selectable
            // primary affordance is absent for it; the dialog itself renders.
            let text = frame.count_not_near((DOCK, 120, width - 40, LOGICAL_H - 60), bg, 16);
            eprintln!("MONGODB-NOAVX {theme} {width_label}: text={text}");
            assert!(
                text > 1000,
                "{name}: no-AVX create dialog is blank ({text})"
            );
        }
    }
}

#[test]
fn renders_mongodb_views_in_both_themes_and_widths() {
    type Case = (&'static str, super::Build);
    let cases: &[Case] = &[
        ("mongodb-overview", Workspace::preview_mongodb_overview),
        (
            "mongodb-lib-missing",
            Workspace::preview_mongodb_lib_missing,
        ),
        (
            "mongodb-create-failed",
            Workspace::preview_mongodb_create_failed,
        ),
        ("mongodb-databases", Workspace::preview_mongodb_databases),
        (
            "mongodb-users-secret",
            Workspace::preview_mongodb_users_secret,
        ),
        ("mongodb-drop-db", Workspace::preview_mongodb_drop_dialog),
        (
            "mongodb-runtimes",
            Workspace::preview_mongodb_runtime_remove,
        ),
    ];
    for (stem, build) in cases {
        for (dark, theme) in [(true, "dark"), (false, "light")] {
            for (width, width_label) in [(WIDE, "1280"), (NARROW, "900")] {
                let name = format!("{stem}-{theme}-{width_label}.png");
                let frame = render_sized(dark, &name, *build, width, LOGICAL_H);
                let bg = if dark { dark_bg() } else { light_bg() };
                let text = frame.count_not_near((DOCK, 80, width - 20, LOGICAL_H - 40), bg, 16);
                eprintln!("MONGODB {stem} {theme} {width_label}: text={text}");
                assert!(text > 1000, "{name}: view is blank ({text})");
            }
        }
    }
}
