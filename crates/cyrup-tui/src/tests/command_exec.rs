//! Command-execution + selector-trigger wiring tests (spec/tui/04 §2.3; gaps 2/11/1).
//!
//! Drive `App::handle_input` with a submitted slash line and assert the routed [`AppAction`]: in-crate
//! effects (open the dependency-free selectors, push info blocks, quit) vs. session/data-bound effects
//! surfaced as [`AppCommand`] for the run loop.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use super::harness::*;
use crate::crossterm::event::KeyCode;
use crate::{App, AppAction, AppCommand, Entry, SelectorKind, UiTheme};
use ratatui::backend::TestBackend;

/// Submit `line` through the real editor → dispatch path, returning the resulting [`AppAction`].
fn submit(app: &mut App<TestBackend>, line: &str) -> AppAction {
    app.editor_mut().set_text(line);
    app.handle_input(&key(KeyCode::Enter))
}

fn new_app() -> App<TestBackend> {
    App::new(TestBackend::new(80, 24), UiTheme::dark()).unwrap()
}

#[test]
fn data_bound_commands_route_to_open_selector() {
    let mut app = new_app();
    // `/model` (no arg) routes to the model command with no search term (F6: exact-match/pre-filter is
    // resolved by the run loop against the live catalog; a bare `/model` opens the unfiltered picker).
    assert_eq!(
        submit(&mut app, "/model"),
        AppAction::Command(AppCommand::ModelCommand(None))
    );
    // `/model <text>` threads the argument (exact match → set directly; partial → pre-filtered picker).
    assert_eq!(
        submit(&mut app, "/model qwen"),
        AppAction::Command(AppCommand::ModelCommand(Some("qwen".to_string())))
    );
    assert_eq!(
        submit(&mut app, "/settings"),
        AppAction::Command(AppCommand::OpenSelector(SelectorKind::Settings))
    );
    assert_eq!(
        submit(&mut app, "/tree"),
        AppAction::Command(AppCommand::OpenSelector(SelectorKind::Tree))
    );
    assert_eq!(
        submit(&mut app, "/resume"),
        AppAction::Command(AppCommand::OpenSelector(SelectorKind::Session))
    );
    // `/login [provider]` threads its argument the same way `/model` does (`handleLoginCommand`,
    // interactive-mode.ts:2810): the run loop resolves it against the live registry + credential
    // store, because a match may start the login outright with no picker at all.
    assert_eq!(
        submit(&mut app, "/login"),
        AppAction::Command(AppCommand::LoginCommand(None))
    );
    assert_eq!(
        submit(&mut app, "/login anthropic"),
        AppAction::Command(AppCommand::LoginCommand(Some("anthropic".to_string())))
    );
    assert_eq!(
        submit(&mut app, "/logout"),
        AppAction::Command(AppCommand::OpenSelector(SelectorKind::Logout))
    );
}

#[test]
fn lifecycle_commands_route_with_arguments() {
    let mut app = new_app();
    assert_eq!(
        submit(&mut app, "/new"),
        AppAction::Command(AppCommand::NewSession)
    );
    assert_eq!(
        submit(&mut app, "/compact tighten it"),
        AppAction::Command(AppCommand::Compact(Some("tighten it".to_string())))
    );
    assert_eq!(
        submit(&mut app, "/compact"),
        AppAction::Command(AppCommand::Compact(None))
    );
    assert_eq!(
        submit(&mut app, "/name my session"),
        AppAction::Command(AppCommand::SetName("my session".to_string()))
    );
    assert_eq!(
        submit(&mut app, "/export out.jsonl"),
        AppAction::Command(AppCommand::Export(Some("out.jsonl".to_string())))
    );
    assert_eq!(
        submit(&mut app, "/copy"),
        // TUI-097 — `/copy` calls `handleCopyCommand()` with NO options
        // (`interactive-mode.ts:3008` @v0.85.1), so `preferSelection` is falsy.
        AppAction::Command(AppCommand::Copy {
            prefer_selection: false
        })
    );
    assert_eq!(
        submit(&mut app, "/session"),
        AppAction::Command(AppCommand::SessionInfo)
    );
}

#[test]
fn quit_command_quits() {
    let mut app = new_app();
    assert_eq!(submit(&mut app, "/quit"), AppAction::Quit);
}

/// MIRROR of the `/hotkeys` envelope fix. `/changelog` (interactive-mode.ts:6067-6072) builds the
/// byte-identical component stack to `/hotkeys` (:6197-6203) — same `Spacer/DynamicBorder/Text(…,1,0)/
/// Spacer/Markdown(…,1,1)/DynamicBorder` — so the same `Entry::Block` correction must show up here:
/// the title inset one column, the body inset one column with a `paddingY` blank on each side.
#[test]
fn changelog_block_mirrors_the_hotkeys_envelope() {
    let mut app = new_app();
    assert_eq!(submit(&mut app, "/changelog"), AppAction::Redraw);
    app.draw().unwrap();
    let text = app.scrollback_text();
    let rows: Vec<&str> = text.lines().collect();
    let rule = "─".repeat(80);
    let top = rows
        .iter()
        .position(|r| r.trim_end() == rule)
        .expect("opening rule");
    assert_eq!(
        rows[top + 1],
        " What's New",
        "title inset by Text's paddingX 1:\n{text}"
    );
    assert!(
        rows[top + 2].trim().is_empty(),
        "Spacer(1) after the title:\n{text}"
    );
    assert!(
        rows[top + 3].trim().is_empty(),
        "Markdown paddingY blank:\n{text}"
    );
    // TUI-011 — this asserted the literal `" No changelog entries found."`, which was the stub's
    // output and is what the row warned would break "the moment a real CHANGELOG.md exists, because
    // `rows[top+4]` is then a rendered markdown heading". It is. The row said to DELETE this test;
    // only its BODY expectation was stub-derived, and the envelope assertions around it are real
    // coverage of `Entry::Block`'s stack, so the envelope stays and the body now reads reality.
    assert!(
        rows[top + 4].starts_with(' ') && rows[top + 4].contains("0.1.0"),
        "body inset by Markdown's paddingX 1, the oldest entry first and the newest last:\n{text}"
    );
    // The body is MULTI-LINE now that a real changelog is rendered, so the tail is located rather
    // than assumed at a fixed offset — which is what the one-line stub allowed.
    let close = rows
        .iter()
        .skip(top + 1)
        .position(|r| r.trim_end() == rule)
        .map(|i| i + top + 1)
        .expect("closing rule");
    assert!(
        rows[close - 1].trim().is_empty(),
        "trailing paddingY blank before the closing rule:\n{text}"
    );
    assert!(
        close > top + 5,
        "the body must occupy real rows between the rules:\n{text}"
    );
}

#[test]
fn hotkeys_command_pushes_a_scrollback_block_and_no_overlay() {
    let mut app = new_app();
    assert!(!app.overlay_open());
    assert_eq!(submit(&mut app, "/hotkeys"), AppAction::Redraw);
    // `handleHotkeysCommand` (interactive-mode.ts:6197-6203) calls `chatContainer.addChild(...)` six
    // times and never touches `ui.showOverlay`; the help is scrollback, exactly like `/changelog`
    // (:6067-6072). This assertion previously demanded the opposite.
    assert!(
        !app.overlay_open(),
        "/hotkeys must not open the overlay z-stack"
    );
    assert!(
        app.state()
            .transcript
            .pending()
            .iter()
            .any(|e| matches!(e, Entry::Block { title, .. } if title == "Keyboard Shortcuts")),
        "a `Keyboard Shortcuts` scrollback block is pushed",
    );
}

#[test]
fn confirming_a_data_selector_emits_confirm_selection_command() {
    let mut app = new_app();
    // Open a data-bound model selector directly with injected rows (the run loop normally sources them).
    app.open_data_selector(
        SelectorKind::Model,
        vec![
            (
                "anthropic/opus".to_string(),
                "Claude Opus".to_string(),
                Some("anthropic".to_string()),
            ),
            (
                "openai/gpt".to_string(),
                "GPT".to_string(),
                Some("openai".to_string()),
            ),
        ],
        0,
    );
    assert_eq!(app.active_selector_kind(), Some(SelectorKind::Model));
    // Move to the 2nd row and confirm → AppAction::Command(ConfirmSelection{Model, "openai/gpt"}).
    app.handle_input(&key(KeyCode::Down));
    let action = app.handle_input(&key(KeyCode::Enter));
    assert_eq!(
        action,
        AppAction::Command(AppCommand::ConfirmSelection {
            kind: SelectorKind::Model,
            value: "openai/gpt".to_string()
        })
    );
    // The selector closed on confirm.
    assert_eq!(app.active_selector_kind(), None);
}

#[test]
fn armin_easter_egg_pushes_a_half_block_art_block() {
    let mut app = new_app();
    assert_eq!(submit(&mut app, "/arminsayshi"), AppAction::Redraw);
    // The easter egg is a real rich transcript block (the XBM half-block art), not a status line.
    let block = app
        .state()
        .transcript
        .pending()
        .iter()
        .find_map(|e| match e {
            Entry::Block { title, markdown } if title == "Armin says hi!" => Some(markdown.clone()),
            _ => None,
        })
        .expect("armin art block pushed");
    assert!(
        block.contains('█') || block.contains('▀') || block.contains('▄'),
        "art uses half-block glyphs: {block:?}"
    );
}

/// TUI-079 — `/export` and `/import` route ONE quote-aware token, not the whole remainder
/// (`getPathCommandArgument`, `interactive-mode.ts:5435`/`:5480` @v0.83.0).
///
/// The routing half is asserted here; the helper's own four cases live in `tests::commands`.
#[test]
fn export_and_import_route_one_quote_aware_path_token() {
    let mut app = new_app();
    assert_eq!(
        submit(&mut app, "/export \"my session.html\""),
        AppAction::Command(AppCommand::Export(Some("my session.html".to_string()))),
        "the quotes are stripped and the inner space survives"
    );
    assert_eq!(
        submit(&mut app, "/export a.html junk"),
        AppAction::Command(AppCommand::Export(Some("a.html".to_string()))),
        "a second word is not part of the path"
    );
    assert_eq!(
        submit(&mut app, "/export \"a b"),
        AppAction::Command(AppCommand::Export(None)),
        "an unterminated quote is upstream's `undefined`, i.e. the no-path branch"
    );
    assert_eq!(
        submit(&mut app, "/import 'sess ion.jsonl'"),
        AppAction::Command(AppCommand::Import(Some("sess ion.jsonl".to_string())))
    );
    // Unchanged for the plain case — this is a parse, not a new restriction.
    assert_eq!(
        submit(&mut app, "/export out.jsonl"),
        AppAction::Command(AppCommand::Export(Some("out.jsonl".to_string())))
    );
}

/// TUI-080 — argument-less `/name` is the GETTER, so it must reach the run loop rather than being
/// answered in-crate with a usage line (`handleNameCommand`, `interactive-mode.ts:5632-5644`
/// @v0.83.0: it prints `Session name: …` when a name is set, and only warns when none is).
#[test]
fn a_bare_name_command_routes_to_the_getter() {
    let mut app = new_app();
    assert_eq!(
        submit(&mut app, "/name"),
        AppAction::Command(AppCommand::ShowName)
    );
    // The setter half is untouched.
    assert_eq!(
        submit(&mut app, "/name my session"),
        AppAction::Command(AppCommand::SetName("my session".to_string()))
    );
}
