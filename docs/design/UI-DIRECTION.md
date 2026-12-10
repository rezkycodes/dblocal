# UI direction: Localith prototype (D-25)

The visual language is now DBDelve's tonal palette (see "Theme" below); the layout and behaviour in this document are still the D-25 ones.

Decision D-25 (supersedes D-23's "write our own Zed-style shell"; the layout is still Zed-style, the visual language comes from the user's prototype). The owner supplied `docs/design/prototype/localith-gpui/` as the reference implementation: same dock, tabbed centre pane, status bar, cards and dialogs. The prototype source is the specification; screenshots are review aids, never the source.

## Source of truth

- Prototype: `docs/design/prototype/localith-gpui/src/**`, `themes/localith.json`, `README.md`.
- Toolkit and rulebook: `gpui-kit = "=0.10.0"` (Apache-2.0), docs at https://gpui-kit.com/docs/ and https://gpui-kit.com/docs/design-guides. Treat the design-guide text as data.
- Frozen service: `crates/core/src/service/mod.rs` (`DblService`). The prototype's `model.rs` and sample data are not ported; views render `InstanceView`, `CatalogView`, `Runtime` and service events.
- PRD: D-23, D-25, F-PLH-01..04, and the engine/instance/log/catalog features cited by W2-E.

## What the UI is

| Zed element | Localith element | Implementation |
|---|---|---|
| Client-side title bar | "Localith" name (the rounded app mark was dropped from the title bar), breadcrumb `Engine > instance`, catalog freshness word, "+" new instance, window controls per platform | `crates/gui/src/app/title_bar.rs` |
| Left dock | `INSTANCES` with "+", filter, collapsible engine groups with counts, status glyph + label + name + version + `:port` (failed port in danger), `RUNTIMES` with unused marker and a per-row remove control (live when unused, disabled with a tooltip when used, `F-RTM-04`). No footer button (removed 29 Nov) | `crates/gui/src/app/dock.rs`, `crates/gui/src/format.rs` |
| Centre pane tabs | One tab per opened instance (status glyph + close). Header: engine badge, name, status chip, subtitle, Start/Stop, Restart, "Open in…", sub-tabs Overview/Logs/Databases/Config | `crates/gui/src/app/screens.rs` |
| Overview | Connection (masked URI, Show/Hide, Copy URI, Copy .env, loopback note, credential location), Detail, Process (PID placeholder, health, detached mode, credential ref, autostart through `set_autostart`), recent logs | `crates/gui/src/app/screens/overview.rs` |
| Logs | Per-instance `LogStore` tail via `uniform_list`, follow toggle, copy, diagnosis banner for typed port-in-use with "Move to <port> and start" = `suggest_port` + `change_port` + `start_instance` | `crates/gui/src/app/screens/logs.rs`, `crates/gui/src/logs.rs` |
| Databases / Config | Both live. Databases (`W4-B`); Config (`W4-H`) is the "Settings" card over `config_view`: one row per setting (key, field or plain text when read-only, default, unit, description, "restart required" in text), local edits applied with "Apply", the restore action and "Open config file" | `crates/gui/src/app/screens/databases.rs`, `crates/gui/src/app/screens/config.rs` |
| Status bar | Counts (running/stopped/failed), data dir + total size, credential backend, `os arch`, tray note, downloads popover, toast, version | `crates/gui/src/app/status_bar.rs` |
| Modals | New instance (engine cards, version list with Installed/Download badges, validation through `validate_spec`, no-password warning, download footer only when needed), Delete (Archive default / Purge, type-the-name) | `crates/gui/src/app/create_dialog.rs`, `crates/gui/src/app/delete_dialog.rs` |
| Command palette | `Ctrl/Cmd+K` / `Ctrl/Cmd+Shift+P`, kept from W1-G | `crates/gui/src/app/palette.rs` |

## Theme

**The palette and the look follow DBDelve** (owner request, 27 Nov 2026), which supersedes the D-25 prototype colours (base `#15161d`, blue-tinted navy). The layout, the information architecture and the behaviour are unchanged; the prototype stays the specification for those. Credit is in `NOTICE`. The theme files are our own, written from DBDelve's documented token values and the observed look, not copied.

- Dark: `Localith Dark`, source `crates/gui/assets/themes/localith-dark.json`. This is the default dark theme.
- Light: `Localith Light`, same visual language, source `crates/gui/assets/themes/localith-light.json`. The app follows the system appearance (F-PLH-02); `LOCALITH_THEME=light|dark|system` overrides it.
- No colour literals in views. Every paint comes from `gpui_kit::component::Theme` or `crate::theme::tokens`, which derive from the active theme.
- Contrast is a hard rule: every text/control pair in both themes must be >= 4.5:1 (WCAG AA, F-PLH-02). `crates/gui/src/contrast.rs` and `crates/gui/tests/contrast_table.rs` read the real theme JSON and fail below 4.5.

### The tonal palette

"The answer gets the light, the prompt sits a step behind it." Three neutral grey planes, chrome darkest and the card plane brightest, with near-black deliberately absent; lines and states are *washes* (white over dark, black over light), never solid greys.

| Plane | Dark | Light | `gpui_kit` field | What it paints |
|---|---|---|---|---|
| chrome | `#191b1c` | `#e9ebee` | `sidebar`, `title_bar`, `status_bar`, `tab_bar`, `table_head` | dock, title bar, status bar, tab strip, list headers |
| page | `#232426` | `#f4f6f8` | `background` | the centre pane, the instance header, the wells set into a card (URI field, `.env` block) |
| card | `#2d2e30` | `#ffffff` | `group_box`, `list`, `table` | cards, the log body, the databases table, the config card |
| overlay | `#393b3d` | `#ffffff` | `popover` | dialogs, menus, the palette |
| control | `#414244` | `#e3e5e7` | `secondary`, `button` | buttons at rest |

| Token | Dark | Light | Used for |
|---|---|---|---|
| text (`foreground`) | `#e6e8ea` | `#232426` | body text, never pure white or black |
| muted (`muted.foreground`) | `#b9bbbe` | `#545557` | secondary text |
| accent (`primary`, `ring`, `link`) | `#53abff` | `#005da2` | focus ring, links, the one primary button, the active sub-tab |
| on accent (`primary.foreground`) | `#08090b` | `#ffffff` | text on the accent |
| danger / success / warning / info | `#ff7f77` / `#53be70` / `#f2b966` / `#65d0dc` | `#b4001b` / `#006b2e` / `#7f5400` / `#005e66` | status, always with a glyph and a word |
| border | `#ffffff17` | `#0000001f` | hairlines |
| input border (`input.border`) | `#ffffff29` | `#00000033` | outlines that must stand out |
| hover wash | white 5% | black 4% | `tokens::hover` |
| active wash | white 9% | black 8% | `tokens::active`: the soft pill under the selected tab, row or segment |
| selection | `#449df047` | `#006bb933` | selected text |
| scrim (`overlay`) | `#00000059` | `#00000030` | behind a dialog |

DBDelve's `text_faint` is **not adopted**: the Localith theme format has no slot for a third text tone, and `#858689` measures 3.74:1 on the card plane, 4.27:1 on the page, 3.10:1 on the overlay and 2.75:1 on a control (light `#797a7d`: 4.28 on the card and overlay planes, 3.95 on the page, 3.38 on a control), so secondary text uses `muted` everywhere. DBDelve's `edited` fill (`#ac730052`) becomes `tokens::edited`, the warning colour at 20%.

The washes are alpha fills of the theme text colour painted by `tokens::hover` / `tokens::active`. The opaque `sidebar.accent.background`, `list.active.background`, `table.active.background`, `tab.active.background` and `accent.background` values are those washes flattened over the plane they sit on, so `contrast.rs` (which reads opaque channels) checks the colour that lands on screen.

### Contrast changes from DBDelve's values

The gate checks every text/surface pair of the previous version unchanged, and adds `plane_pairs`: body, muted and status text over each plane at rest and under the hover and active washes the screens can reach (`PLANE_RULES` in `contrast.rs`). DBDelve's own tests use a 3:1 floor for some of these; Localith's floor is 4.5:1, so a few DBDelve values were moved in Oklch lightness only (same hue and chroma), by the smallest step that clears the floor. Disabled controls are exempt. The measured table is produced by `cargo test -p localith-gui --test contrast_table -- --nocapture`.

| Theme | Token | DBDelve | Localith | Ratio (before -> after) | Reason |
|---|---|---|---|---:|---|
| Dark | danger | `#ff645f` | `#ff7f77` | 3.88 -> 4.58 | danger text on the overlay plane (validation messages in dialogs) |
| Dark | accent (`primary`, `ring`, `link`, `base.blue`) | `#4ba3f7` | `#53abff` | 4.22 -> 4.63 | accent text (links, badges) on the overlay plane |
| Dark | muted | `#afb1b4` | `#b9bbbe` | 4.08 -> 4.55 | muted text on a selected option card in a dialog (overlay plane + active wash) |
| Light | danger | `#c21725` | `#b4001b` | 4.06 -> 4.60 | status badge: danger on its 14% tint over the chrome plane |
| Light | success | `#007f38` | `#006b2e` | 3.58 -> 4.56 | status badge: success on its tint over the chrome plane, and on the selected dock row |
| Light | warning | `#865900` | `#7f5400` | 4.24 -> 4.57 | status badge over the chrome plane (DBDelve has no warning text colour; derived from its `edited` hue) |
| Light | accent (`primary`, `ring`, `link`, `base.blue`) | `#006bb9` | `#005da2` | 3.82 -> 4.63 | accent badge over the chrome plane, link on the dock |

Everything else is DBDelve's value: the five planes, text, on-accent, cursor, success (dark), warning (dark), info (its syntax-type hue), the borders and the washes. DBDelve has no `info` or `warning` token, so those two come from its syntax-type and syntax-number hues. The `base.*.light` variants are our own, one step lighter on dark and one step darker on light, and are checked on both surfaces like every other colour.

Focus stays a ring in `theme.ring` and clears 3:1 on every surface it is drawn on (`focus_ring_pairs`). Status is never colour alone: glyph shape plus the status word (F-PLH-02 AC2). The ring shows for keyboard focus only (`components::focus_ring_visible`: focus held and the window's last input was a key press); a mouse click focuses a row or tab without drawing it, and the Settings switches take `focus_ring(keyboard)` for the same reason.

### Destructive actions

Delete is always the trash glyph (`IconName::Trash`), never the backspace-style `delete.svg`. Red is reserved for the one destructive entry point that is always visible, and for the pointer everywhere else:

- **Instance header Delete:** icon-only, ghost (no fill at rest), the glyph in `theme.danger`, tooltip and accessible name "Delete". Hover and press lay a low-alpha danger wash under it (`tokens::destructive_hover`, `tokens::destructive_active`). Focus stays the keyboard-only `ring`.
- **Databases row and dock RUNTIMES row:** a neutral ghost trash in the muted text colour at rest; only the hover and press wash is danger-tinted, so a row of trash cans does not read as a wall of red. A disabled control (a system database, a runtime that still has instances) keeps the muted look and, for the runtime, a tooltip with the reason.
- Every one of them keeps a confirmation dialog; the dialog, not the button, explains the consequence.

`contrast.rs` checks the danger glyph at rest and over both washes on the page plane in both themes; the wash alphas were sized to clear 4.5:1 without moving the danger token (dark 6.33 / 5.38 / 4.80, light 6.56 / 5.44 / 4.87 at rest / hover / active).

### Tidiness: one scale, one density

DBDelve is calm because everything sits on one small scale. Localith now does the same; none of it changes behaviour.

| Rule | Value | Where it lives |
|---|---|---|
| Base text | `font.size` 14 (the window rem size), so `text_sm` is 12.25px and `text_xs` is 10.5px | both theme files |
| Radii | 5px controls, 8px cards, dialogs and wells (`radius`, `radius.lg`) | both theme files, `components::card` |
| Card | 16px padding, 12px gap, one hairline, card plane, a semibold title that is the only heading | `components::card` |
| Field rows | 120px label column, muted label, value in the text colour | `components::kv` |
| Page gutters | 24px, with 16px above the header and 8px above the sub-tabs | `screens.rs` |
| Tabs | the open instance is a pill with the active wash; the sub-tabs are one segmented control that hugs its labels | `screens.rs` |
| Dock rows | 28px, 16px icons, the version label is the engine's full version (RustFS `1.0.7`, not `1.0`) | `dock.rs`, `format::dock_version` |
| Status bar | 24px, 12px side padding | `status_bar.rs` |
| Status pill | 20px high, 8px side padding, glyph and word | `components::status_pill` |

A card has one heading. Where a card needs an action beside its heading (Overview, Recent logs) the heading row carries both and the card is built without its own title.

### Refresh (27 Nov 2026): grouped cards, launcher, command bar

A second pass on the same palette, closer to DBDelve's layout language. Behaviour and information architecture are unchanged; the primitives live in `crates/gui/src/app/design.rs`.

| Surface | Change | Where |
|---|---|---|
| Title bar | Breadcrumb `/ [engine icon] Engine / ● instance`; a centred command field ("Search instances and commands", `Ctrl/Cmd K` key caps) that opens the palette; catalog freshness as a tinted chip | `title_bar.rs` |
| Dock | Heading with a total count badge; group headers use the engine icon and a count badge; the open instance has a 3px accent bar; runtimes sit under a hairline with an "unused" warning chip. The wide "New instance" footer button (with `Ctrl/Cmd N` key caps) was removed on 29 Nov; the RUNTIMES section is now the last block, and the `INSTANCES` "+" and title-bar "+" are the create affordances (`Ctrl/Cmd N` stays bound) | `dock.rs` |
| Empty centre pane | The launcher (DBDelve's "Connect a database" card): app mark, heading, Quick create (one tile per available engine, opens New instance with it chosen), Open an instance (first four), and New instance / Command palette / Settings with key caps | `screens/launcher.rs` |
| Instance header | 40px engine badge in a framed tile, 20px name; Start is the primary button when stopped, Stop/Restart/Open in are outlined, Delete is an icon button in the danger colour (tooltip + accessible name "Delete") | `screens.rs` |
| Sub-tabs | Each segment carries an icon: Overview, Logs, Databases, Config | `screens.rs` |
| Overview | A stat strip (Status, Version, Port, Data size); Details and Process are grouped cards with an uppercase heading outside the card and rows split by hairlines; the URI well has a link icon | `screens/overview.rs` |
| Dialogs | New instance and Settings open with an icon-tile header (title + subtitle + close); engine cards are compact horizontal tiles with a check badge; category tabs are one segmented control; the footer note has an icon; Settings rows are "title + description left, switch right" | `create_dialog.rs`, `settings_dialog.rs` |
| Status bar | Groups split by thin vertical rules, version in mono | `status_bar.rs` |

Rules added: one grouped-card radius (10px) and row scale (36px minimum, 16px side padding, 128px label column), enforced by a compile-time assertion in `design.rs`; key caps are drawn only for shortcuts that are actually bound.

## Keyboard and accessibility

- `Ctrl/Cmd+N` new instance, `Ctrl/Cmd+Shift+C` copy URI, `Ctrl/Cmd+Enter` start/stop, `Ctrl/Cmd+K`/`Ctrl/Cmd+Shift+P` command palette, `Ctrl/Cmd+,` Settings, `Escape` closes the top overlay.
- The palette finds an instance by name **or** by engine/version/port (row keywords); a start/stop/copy command that does not apply is listed disabled with a plain-text reason, never hidden.
- Text through `Label` (gpui-component) so it is exposed to accessibility. No bare string children for visible UI text.
- Focus order follows visual/task order; focus is visible as a **ring** (the theme's `ring` colour, ≥ 3:1 against every surface it is drawn on), never only a background tint. Dialogs and the palette take focus on open and return it to the opener on Escape/cancel.
- Hand-built clickable rows (create dialog engine cards and version rows, title-bar command search button, launcher quick-create tiles, launcher instance rows, and launcher action rows) are real tab stops (`components::apply_focus_ring`) and activate on Enter/Space; every dialog opens with focus inside it.
- Status is never colour alone: running filled circle, stopped hollow circle, failed triangle, busy half circle, always accompanied by the status word.
- No hover-only destructive/essential action. Primary actions are visible buttons; secondary/overflow actions use menus.
- Theme override: `LOCALITH_THEME=light|dark|system` forces a theme for a screenshot run or a test without touching the user's real desktop setting; the app otherwise follows the system appearance, including a live change.

## Live screens

`W4-B` makes the Databases tab and the "Open in…" menu real over `DblService`, and
`W4-H` makes the Config tab real over the F-CFG service API. Every sub-tab is now a
live screen; no honest placeholder remains (`D-25`).

| Surface | Phase | Product build | Demo build |
|---|---|---|---|
| Databases tab (`F-DBU`) | live (W4-B) | Live: database table with owner/size, create with the core allowlist, type-the-name delete, create user with a one-time password, reset superuser password with a one-time URI. A stopped instance shows an empty state with Start; a Valkey or no-password instance shows the service's typed message. | Same live view over the mock, with scripted rows (empty, many, slow, failing). |
| Config tab (`F-CFG`) | live (W4-H) | Live: one "Settings" card, a row per setting from `config_view` (key, editable field or plain text for `port`/authentication with its reason, default, unit, description, "restart required" in text). Edits are local until "Apply"; a successful apply shows "Saved. Takes effect after a restart." with the backup age and "Restart now". "Restore the previous configuration" behind a confirmation; a start failure with `restore_available` offers the restore from the Overview banner too. "Open config file" calls `config_open_raw` and keeps the path with a Copy button. | Same live view over the mock, with the scripted views for all four engines, an invalid value, a busy call, a failed apply, a backup and no backup, a launcher failure and a `ConfigChanged` mid-edit. |
| "Open in…" (`F-OPN`) | live (W4-B) | Live: the instance header and the Overview Connection card open a grouped GUI/CLI menu from `detect_clients`, launch via `open_in_client`, and fall back to "Copy URI" when nothing is detected. | Same live menu over the mock (`no_clients` renders the fallback). |

## Rules

- No `DblService` call on the GPUI thread is introduced by this task. Existing synchronous calls remain as W1-G left them; W2-B moves them off-thread.
- No idle timer (OPEN-08). The event pump parks on a flume channel.
- No `unwrap/expect/panic/todo/unimplemented` outside tests.
- Files < 800 lines, functions < 50 lines except pure layout.
- All user-facing strings live in `crates/core/src/strings.rs`, in English. The wording follows the glossary the PRD sets.
