//! Every `--yes` / `--confirm` / terminal combination of `db drop`, checked
//! against what is left in the mock service afterwards.

use localith_core::service::DblService;

use crate::cli::{Command, DbCommand, EXIT_BAD_ARGS, EXIT_OK};

use super::{run_cmd_with, seeded_app};

const NAME: &str = "shop_db";
const MISMATCH: &str = "does not match";

/// What `--confirm` carries.
#[derive(Debug, Clone, Copy)]
enum Confirm {
    Absent,
    Matching,
    Wrong,
    Empty,
}

impl Confirm {
    fn value(self) -> Option<String> {
        match self {
            Self::Absent => None,
            Self::Matching => Some(NAME.to_owned()),
            Self::Wrong => Some("other_db".to_owned()),
            Self::Empty => Some(String::new()),
        }
    }
}

/// Runs `db drop` and reports `(exit code, stderr, still exists, prompted)`.
fn drop_database(
    yes: bool,
    confirm: Confirm,
    interactive: bool,
    typed: &'static str,
) -> (u8, String, bool, bool) {
    let (service, id) = seeded_app();
    service.create_database(&id, NAME).expect("create");
    let prompted = std::cell::Cell::new(false);
    let command = Command::Db {
        command: DbCommand::Drop {
            instance: "app".into(),
            name: NAME.into(),
            yes,
            confirm: confirm.value(),
        },
    };
    let (code, out, err) = run_cmd_with(&service, &command, interactive, &|| {
        prompted.set(true);
        Some(format!("{typed}\n"))
    });
    assert_eq!(out, "", "stdout is not data for drop");
    let exists = service
        .list_databases(&id)
        .expect("list")
        .iter()
        .any(|database| database.name() == NAME);
    (code, err, exists, prompted.get())
}

#[test]
fn a_given_confirm_must_match_with_or_without_yes() {
    for yes in [false, true] {
        for interactive in [false, true] {
            for confirm in [Confirm::Wrong, Confirm::Empty] {
                // The prompt would answer correctly; it must not be consulted.
                let (code, err, exists, prompted) = drop_database(yes, confirm, interactive, NAME);
                let case = format!("yes={yes} interactive={interactive} {confirm:?}");
                assert_eq!(code, EXIT_BAD_ARGS, "{case}: {err}");
                assert!(err.contains(MISMATCH), "{case}: {err}");
                assert!(exists, "{case}: nothing may be dropped");
                assert!(!prompted, "{case}");
            }
        }
    }
}

#[test]
fn a_matching_confirm_drops_with_or_without_yes() {
    for yes in [false, true] {
        for interactive in [false, true] {
            let (code, err, exists, prompted) =
                drop_database(yes, Confirm::Matching, interactive, "unused");
            let case = format!("yes={yes} interactive={interactive}");
            assert_eq!(code, EXIT_OK, "{case}: {err}");
            assert!(!exists, "{case}");
            assert!(!prompted, "{case}");
        }
    }
}

#[test]
fn yes_alone_drops_without_a_prompt() {
    for interactive in [false, true] {
        let (code, err, exists, prompted) =
            drop_database(true, Confirm::Absent, interactive, "other_db");
        assert_eq!(code, EXIT_OK, "interactive={interactive}: {err}");
        assert!(!exists);
        assert!(!prompted);
    }
}

#[test]
fn neither_flag_prompts_on_a_terminal_and_refuses_otherwise() {
    let (code, _, exists, prompted) = drop_database(false, Confirm::Absent, true, NAME);
    assert_eq!((code, exists, prompted), (EXIT_OK, false, true));

    let (code, err, exists, prompted) = drop_database(false, Confirm::Absent, true, "other_db");
    assert_eq!(
        (code, exists, prompted),
        (EXIT_BAD_ARGS, true, true),
        "{err}"
    );

    let (code, err, exists, prompted) = drop_database(false, Confirm::Absent, false, NAME);
    assert_eq!(
        (code, exists, prompted),
        (EXIT_BAD_ARGS, true, false),
        "{err}"
    );
    assert!(err.contains("--confirm"), "{err}");
}
