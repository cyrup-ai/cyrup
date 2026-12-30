//! JSON keybindings loader tests (spec/tui/07 §3.9; `core/keybindings.ts:14-262`).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use crate::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use crate::{
    Action, EditorAction, EditorKeymap, Key, Keymap, ModelsAction, ModelsKeymap, SelectAction,
    SelectKeymap,
};

fn key(code: KeyCode, mods: KeyModifiers) -> KeyEvent {
    KeyEvent::new(code, mods)
}

#[test]
fn keymap_merge_json_rebinds_global_actions() {
    let mut km = Keymap::default();
    // Default: Esc → Interrupt. Rebind interrupt to ctrl+g and exit to a two-key set.
    km.merge_json(r#"{ "app.interrupt": "ctrl+g", "app.exit": ["ctrl+x", "ctrl+q"] }"#)
        .unwrap();

    // Esc no longer interrupts (the old key was dropped on rebind).
    assert_eq!(km.action_for(&key(KeyCode::Esc, KeyModifiers::NONE)), None);
    assert_eq!(
        km.action_for(&key(KeyCode::Char('g'), KeyModifiers::CONTROL)),
        Some(Action::Interrupt)
    );
    // Both exit keys resolve.
    assert_eq!(
        km.action_for(&key(KeyCode::Char('x'), KeyModifiers::CONTROL)),
        Some(Action::Quit)
    );
    assert_eq!(
        km.action_for(&key(KeyCode::Char('q'), KeyModifiers::CONTROL)),
        Some(Action::Quit)
    );
    // Untouched defaults survive (Ctrl+T → toggle thinking).
    assert_eq!(
        km.action_for(&key(KeyCode::Char('t'), KeyModifiers::CONTROL)),
        Some(Action::ThinkingToggle)
    );
}

#[test]
fn select_and_editor_maps_merge_their_own_ids_only() {
    // A single document can carry app/select/editor ids; each map picks only its own.
    let doc = r#"{
        "app.interrupt": "ctrl+g",
        "tui.select.confirm": "ctrl+y",
        "tui.input.submit": ["ctrl+m"]
    }"#;

    let mut sk = SelectKeymap::default();
    sk.merge_json(doc).unwrap();
    assert_eq!(
        sk.action_for(&key(KeyCode::Char('y'), KeyModifiers::CONTROL)),
        Some(SelectAction::Confirm)
    );
    // The app id is ignored by the select map (no panic, no spurious binding).
    assert_eq!(
        sk.action_for(&key(KeyCode::Char('g'), KeyModifiers::CONTROL)),
        None
    );

    let mut ek = EditorKeymap::default();
    ek.merge_json(doc).unwrap();
    assert_eq!(
        ek.action_for(&key(KeyCode::Char('m'), KeyModifiers::CONTROL)),
        Some(EditorAction::Submit)
    );
}

/// TUI-067 — `tui.input.copy` reaches [`EditorAction::PassThrough`], under both the canonical id and
/// pi's legacy bare `copy` (`core/keybindings.ts:260`). Before the arm existed, `merge_entries`'
/// `let Some(action) = from_id(&id) else { continue }` discarded the entry with no diagnostic.
#[test]
fn editor_keymap_merges_tui_input_copy() {
    // Bound to nothing by default, deliberately: cyrup's editor map claims no `ctrl+c`, so the
    // chord already reaches the app tier and upstream's default entry would change nothing here.
    let stock = EditorKeymap::default();
    assert_eq!(
        stock.action_for(&key(KeyCode::Char('q'), KeyModifiers::CONTROL)),
        None
    );
    assert_eq!(stock.key_label(EditorAction::PassThrough), None);

    let mut ek = EditorKeymap::default();
    let issues = ek.merge_json(r#"{ "tui.input.copy": "ctrl+q" }"#).unwrap();
    assert!(issues.is_empty(), "{issues:?}");
    assert_eq!(
        ek.action_for(&key(KeyCode::Char('q'), KeyModifiers::CONTROL)),
        Some(EditorAction::PassThrough)
    );

    // The legacy spelling lands on the same destination through the rename table.
    let mut legacy = EditorKeymap::default();
    legacy.merge_json(r#"{ "copy": "ctrl+q" }"#).unwrap();
    assert_eq!(
        legacy.action_for(&key(KeyCode::Char('q'), KeyModifiers::CONTROL)),
        Some(EditorAction::PassThrough)
    );
    assert_eq!(
        EditorAction::from_id("tui.input.copy"),
        Some(EditorAction::PassThrough)
    );
}

#[test]
fn models_keymap_merges_app_models_ids_only() {
    // The scoped-models bespoke map (`app.models.*`, core/keybindings.ts:150-175) picks only its ids.
    let doc = r#"{
        "app.models.save": "ctrl+enter",
        "app.models.reorderUp": "shift+up",
        "tui.select.confirm": "ctrl+y"
    }"#;
    let mut mk = ModelsKeymap::default();
    mk.merge_json(doc).unwrap();
    // The rebound save key resolves; the old default (ctrl+s) was dropped.
    assert_eq!(
        mk.action_for(&key(KeyCode::Enter, KeyModifiers::CONTROL)),
        Some(ModelsAction::Save)
    );
    assert_eq!(
        mk.action_for(&key(KeyCode::Char('s'), KeyModifiers::CONTROL)),
        None
    );
    assert_eq!(
        mk.action_for(&key(KeyCode::Up, KeyModifiers::SHIFT)),
        Some(ModelsAction::ReorderUp)
    );
    // Defaults untouched by the doc survive (Ctrl+A → enableAll).
    assert_eq!(
        mk.action_for(&key(KeyCode::Char('a'), KeyModifiers::CONTROL)),
        Some(ModelsAction::EnableAll)
    );
}

#[test]
fn key_label_round_trips_through_parse() {
    assert_eq!(Key::parse("ctrl+c").unwrap().label(), "ctrl+c");
    // Both spellings PARSE, but the label is the one upstream uses in its binding table and prints
    // verbatim in every hint: `"app.interrupt": { defaultKeys: "escape" }` (v0.84.1
    // `coding-agent/src/core/keybindings.ts:66`), `"tui.select.cancel": { defaultKeys: ["escape",
    // "ctrl+c"] }` (`tui/src/keybindings.ts:149-152`).
    assert_eq!(Key::parse("esc").unwrap().label(), "escape");
    assert_eq!(Key::parse("escape").unwrap().label(), "escape");
    assert_eq!(Key::parse("shift+tab").unwrap().label(), "shift+tab");
    // The default interrupt key surfaces as the `escape` cancel hint (spec/tui/01 §6.1).
    assert_eq!(
        Keymap::default().key_label(Action::Interrupt).as_deref(),
        Some("escape")
    );
}

#[test]
fn hotkey_cells_match_pis_key_text_for_shift_tab_and_the_page_keys() {
    // TUI-069 / TUI-070. `/hotkeys` renders `formatKeyText(keys_label(action))`
    // (`app.rs`'s `g`/`e` closures), pi renders `formatKeys(getKeys(id))` =
    // `keys.join("/")` (`keybinding-hints.ts:29-40`).
    //
    // `app.thinking.cycle` declares ONE key upstream, `"shift+tab"`
    // (`coding-agent/src/core/keybindings.ts:73-76` @v0.83.0), so pi's cell is `Shift+Tab`.
    // cyrup binds the chord three ways because a terminal reports it three ways; before this
    // fix the cell read `Shift+Tab/Shift+Shift+Tab/Shift+Tab`, whose middle entry is not a
    // chord any terminal sends and which `Key::parse` reads back as plain `Tab`+SHIFT.
    let km = Keymap::default();
    assert_eq!(
        km.keys_label(Action::ThinkingCycle).as_deref(),
        Some("shift+tab")
    );
    assert_eq!(
        crate::chrome::format_key_text(&km.keys_label(Action::ThinkingCycle).unwrap(), true),
        "Shift+Tab"
    );
    assert_eq!(
        Key {
            code: KeyCode::BackTab,
            mods: KeyModifiers::SHIFT
        }
        .label(),
        "shift+tab"
    );

    // `tui.editor.pageUp` / `pageDown` are camelCase `KeyId`s upstream
    // (`tui/src/keybindings.ts:89-90` @v0.83.0) and `formatKeyPart` upper-cases only the first
    // character (`keybinding-hints.ts:12-15`), so pi prints `PageUp` where the lowercased label
    // printed `Pageup`. The camelCase label must still round-trip through `Key::parse`.
    assert_eq!(Key::plain(KeyCode::PageUp).label(), "pageUp");
    assert_eq!(Key::plain(KeyCode::PageDown).label(), "pageDown");
    assert_eq!(Key::parse("pageUp").unwrap(), Key::plain(KeyCode::PageUp));
    assert_eq!(
        Key::parse(&Key::plain(KeyCode::PageDown).label())
            .unwrap()
            .code,
        KeyCode::PageDown
    );
    assert_eq!(crate::chrome::format_key_text("pageUp", true), "PageUp");
    assert_eq!(
        crate::EditorKeymap::default()
            .keys_label(EditorAction::PageUp)
            .as_deref(),
        Some("pageUp/ctrl+pageUp")
    );
}

#[test]
fn malformed_keybindings_json_errors_cleanly() {
    let mut km = Keymap::default();
    assert!(
        km.merge_json("not json").is_err(),
        "garbage json should error"
    );
    assert!(
        km.merge_json("[1,2,3]").is_err(),
        "a non-object document should error"
    );
    // CFG-038 — an invalid key SPEC is no longer a document-level error: the entry is REPORTED
    // rather than thrown. (CFG-103 — since pi `7f9e1198f` the entry is also dropped whole, so the
    // action keeps its default; see `cfg103_*` below.)
    let issues = km
        .merge_json(r#"{ "app.exit": "ctrl+nope+bad+" }"#)
        .unwrap();
    assert_eq!(
        issues.len(),
        1,
        "the bad spec is reported, not thrown: {issues:?}"
    );
    assert_eq!(issues[0].id, "app.exit");
    // Unknown ids are silently ignored (forward-compat), not an error and not an issue.
    assert_eq!(
        km.merge_json(r#"{ "some.future.binding": "ctrl+a" }"#)
            .unwrap(),
        Vec::new()
    );
}

/// CFG-038 — one unusable entry must not discard the rest of the document, and must not be
/// half-applied either.
///
/// **This is a JS→Rust mechanism gap, and the failure was invisible in exactly the way that class
/// of gap always is.** Pi has no all-or-nothing path through `keybindings.json`:
/// `toKeybindingsConfig` (`core/keybindings.ts:275-287` @v0.83.0) drops an off-shape value with a
/// bare `continue` and keeps going, and `rebuild` (`packages/tui/src/keybindings.ts:172-191`)
/// never parses a key at all. cyrup's `merge_json` did `set_action(action, parse_key_values(&value)?)`
/// INSIDE the entry loop, so `?` aborted the merge with the entries ahead of it in
/// `serde_json::Map` iteration order — which is *sorted*, not file order — already applied. The
/// binary then printed `warning: ignoring <path>`, a claim the code had already falsified.
///
/// CFG-103 — SUPERSEDES the second bullet this test used to pin. At v0.83.0 the two rejected
/// shapes had different outcomes (an off-shape value kept the DEFAULT; an unparseable spec was a
/// never-matching `KeyId`, so the action was UNBOUND). pi `7f9e1198f` validates every value against
/// `KeybindingValueSchema` in `toKeybindingsConfig` (`core/keybindings.ts:267-276` @f1b2e77f5), so
/// both shapes now drop the entry and the action keeps its DEFAULT.
#[test]
fn one_bad_entry_does_not_discard_or_half_apply_the_document() {
    let mut km = Keymap::default();
    // `app.exit` sorts BEFORE `app.interrupt`, and `app.suspend` after both, so under the old
    // first-error abort the outcome depended on which of the three was malformed. Make the middle
    // one bad and assert the two on either side of it both landed.
    let issues = km
        .merge_json(
            r#"{
                "app.exit": "ctrl+x",
                "app.interrupt": "ctrl+nope+bad+",
                "app.suspend": "ctrl+w",
                "app.clear": 17
            }"#,
        )
        .unwrap();

    // The entry BEFORE the bad one, in sorted order, applied.
    assert_eq!(
        km.action_for(&key(KeyCode::Char('x'), KeyModifiers::CONTROL)),
        Some(Action::Quit)
    );
    // ...and so did the one AFTER it — the half-application this item names.
    assert_eq!(
        km.action_for(&key(KeyCode::Char('w'), KeyModifiers::CONTROL)),
        Some(Action::Suspend)
    );

    // CFG-103 — the unparseable spec drops the `app.interrupt` entry, so it keeps its `escape`
    // default (pi `7f9e1198f`; under CFG-038's rule it was left unbound).
    assert_eq!(
        km.action_for(&key(KeyCode::Esc, KeyModifiers::NONE)),
        Some(Action::Interrupt),
        "an entry with an invalid spec is dropped whole, so the action keeps its default"
    );
    // The off-shape value is dropped from the config entirely, so `app.clear` keeps its Ctrl+C
    // default — `toKeybindingsConfig`'s missing `else`.
    assert_eq!(
        km.action_for(&key(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        Some(Action::Clear),
        "a non-string value is skipped, so the action keeps its default"
    );

    // Both rejects are reported, by id, so the binary can name them.
    let mut ids: Vec<&str> = issues.iter().map(|i| i.id.as_str()).collect();
    ids.sort_unstable();
    assert_eq!(ids, vec!["app.clear", "app.interrupt"], "{issues:?}");
}

/// CFG-038, the array leg: `["ctrl+x", 7]` is not an array of strings, so Pi's
/// `binding.every((entry) => typeof entry === "string")` is false and the WHOLE entry is dropped —
/// `ctrl+x` must not be applied on its own.
#[test]
fn an_array_with_a_non_string_element_drops_the_whole_entry() {
    let mut km = Keymap::default();
    let issues = km.merge_json(r#"{ "app.exit": ["ctrl+x", 7] }"#).unwrap();
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].id, "app.exit");
    // Ctrl+X is `app.message.copy` by default, so the proof that the rejected array's first element
    // did not take effect is that Ctrl+X still resolves to THAT action rather than to `Quit`.
    assert_eq!(
        km.action_for(&key(KeyCode::Char('x'), KeyModifiers::CONTROL)),
        Some(Action::MessageCopy),
        "no element of a rejected array may take effect"
    );
    assert_eq!(
        km.action_for(&key(KeyCode::Char('d'), KeyModifiers::CONTROL)),
        Some(Action::Quit),
        "the action keeps its default"
    );
}

// ---- TUI-028 / TUI-035: the id namespace -----------------------------------------------------

/// TUI-028 — pi's canonical editor/input ids must resolve.
///
/// cyrup shipped a bare `editor.*` namespace that matches **neither** pi's current
/// `tui.editor.*` / `tui.input.*` (`packages/tui/src/keybindings.ts:9-32`, already the spelling at
/// the ported baseline `v0.83.0`) **nor** pi's legacy bare names (`cursorUp`, `pageUp`, `newLine`,
/// … — the left column of `coding-agent/src/core/keybindings.ts:209-269`
/// `KEYBINDING_NAME_MIGRATIONS`). So all 24 editor/input bindings written from either era of pi's
/// documentation were silently inert: `merge_json` ignores an unknown id with no error and no
/// diagnostic, and the defaults just stayed.
#[test]
fn pis_canonical_editor_and_input_ids_resolve() {
    for (id, want) in [
        ("tui.editor.cursorWordLeft", EditorAction::CursorWordLeft),
        ("tui.editor.deleteToLineEnd", EditorAction::DeleteToLineEnd),
        ("tui.editor.undo", EditorAction::Undo),
        ("tui.editor.pageUp", EditorAction::PageUp),
        ("tui.input.newLine", EditorAction::NewLine),
        ("tui.input.submit", EditorAction::Submit),
        ("tui.input.tab", EditorAction::Tab),
    ] {
        assert_eq!(
            EditorAction::from_id(id),
            Some(want),
            "pi's id `{id}` must resolve"
        );
    }
}

/// pi's LEGACY bare names — the keys `KEYBINDING_NAME_MIGRATIONS` maps
/// (`core/keybindings.ts:240-300` @v0.87.1) — are what a pi user's older `keybindings.json` carries.
/// They reach the editor map through the rename every `merge_json` applies first, exactly as pi's
/// `loadFromFile` migrates before `rebuild()` — never as ids of their own.
#[test]
fn pis_legacy_bare_names_resolve_through_the_migration() {
    let mut ek = EditorKeymap::default();
    let issues = ek
        .merge_json(r#"{ "cursorUp": "alt+k", "newLine": "ctrl+j" }"#)
        .unwrap();
    assert!(issues.is_empty(), "{issues:?}");
    assert_eq!(
        ek.action_for(&key(KeyCode::Char('k'), KeyModifiers::ALT)),
        Some(EditorAction::CursorUp)
    );
    assert_eq!(
        ek.action_for(&key(KeyCode::Char('j'), KeyModifiers::CONTROL)),
        Some(EditorAction::NewLine)
    );
    assert_eq!(EditorAction::from_id("cursorUp"), None);
}

/// Every id pi v0.87.1 defines: the 47 `TUI_KEYBINDINGS` ids (`packages/tui/src/keybindings.ts`)
/// and the 43 `AppKeybindings` ids (`coding-agent/src/core/keybindings.ts:14-57`).
const PI_IDS: [&str; 90] = [
    "tui.editor.cursorUp",
    "tui.editor.cursorDown",
    "tui.editor.cursorLeft",
    "tui.editor.cursorRight",
    "tui.editor.cursorWordLeft",
    "tui.editor.cursorWordRight",
    "tui.editor.cursorLineStart",
    "tui.editor.cursorLineEnd",
    "tui.editor.jumpForward",
    "tui.editor.jumpBackward",
    "tui.editor.pageUp",
    "tui.editor.pageDown",
    "tui.editor.historyPrevious",
    "tui.editor.historyNext",
    "tui.editor.deleteCharBackward",
    "tui.editor.deleteCharForward",
    "tui.editor.deleteWordBackward",
    "tui.editor.deleteWordForward",
    "tui.editor.deleteToLineStart",
    "tui.editor.deleteToLineEnd",
    "tui.editor.yank",
    "tui.editor.yankPop",
    "tui.editor.undo",
    "tui.input.newLine",
    "tui.input.submit",
    "tui.input.tab",
    "tui.input.copy",
    "tui.select.up",
    "tui.select.down",
    "tui.select.pageUp",
    "tui.select.pageDown",
    "tui.select.confirm",
    "tui.select.cancel",
    "tui.altScreen.pageUp",
    "tui.altScreen.pageDown",
    "tui.altScreen.halfPageUp",
    "tui.altScreen.halfPageDown",
    "tui.altScreen.lineUp",
    "tui.altScreen.lineDown",
    "tui.altScreen.previousPrompt",
    "tui.altScreen.nextPrompt",
    "tui.altScreen.top",
    "tui.altScreen.bottom",
    "tui.altScreen.search",
    "tui.altScreen.searchNext",
    "tui.altScreen.searchPrevious",
    "tui.altScreen.searchClose",
    "app.interrupt",
    "app.clear",
    "app.exit",
    "app.suspend",
    "app.thinking.cycle",
    "app.thinking.save",
    "app.model.cycleForward",
    "app.model.cycleBackward",
    "app.model.select",
    "app.tools.expand",
    "app.thinking.toggle",
    "app.session.toggleNamedFilter",
    "app.editor.external",
    "app.message.copy",
    "app.message.followUp",
    "app.message.dequeue",
    "app.clipboard.pasteImage",
    "app.session.new",
    "app.session.tree",
    "app.session.fork",
    "app.session.resume",
    "app.tree.foldOrUp",
    "app.tree.unfoldOrDown",
    "app.tree.editLabel",
    "app.tree.toggleLabelTimestamp",
    "app.session.togglePath",
    "app.session.toggleSort",
    "app.session.rename",
    "app.session.delete",
    "app.session.deleteNoninvasive",
    "app.models.save",
    "app.models.enableAll",
    "app.models.clearAll",
    "app.models.toggleProvider",
    "app.models.reorderUp",
    "app.models.reorderDown",
    "app.tree.filter.default",
    "app.tree.filter.noTools",
    "app.tree.filter.userOnly",
    "app.tree.filter.labeledOnly",
    "app.tree.filter.all",
    "app.tree.filter.cycleForward",
    "app.tree.filter.cycleBackward",
];

/// **TUI-065 / TUI-066.** The ids cyrup used to accept on top of pi's: the bare `editor.*`
/// namespace (24), `tui.autocomplete.*` (5) and `app.pageUp` / `app.pageDown`. pi defines none of
/// them, so its `rebuild()` skips every one (`packages/tui/src/keybindings.ts` `if (!(keybinding in
/// this.definitions)) continue`). Loaded through the production path they now change nothing and
/// raise no issue — the same outcome as any other id pi does not know.
#[test]
fn cyrups_former_invented_ids_are_inert_like_any_unknown_id() {
    let invented = [
        "editor.cursorLeft",
        "editor.cursorRight",
        "editor.cursorUp",
        "editor.cursorDown",
        "editor.cursorWordLeft",
        "editor.cursorWordRight",
        "editor.cursorLineStart",
        "editor.cursorLineEnd",
        "editor.deleteCharBackward",
        "editor.deleteCharForward",
        "editor.deleteWordBackward",
        "editor.deleteWordForward",
        "editor.deleteToLineStart",
        "editor.deleteToLineEnd",
        "editor.yank",
        "editor.yankPop",
        "editor.undo",
        "editor.jumpForward",
        "editor.jumpBackward",
        "editor.pageUp",
        "editor.pageDown",
        "editor.newLine",
        "editor.submit",
        "editor.tab",
        "tui.autocomplete.previous",
        "tui.autocomplete.next",
        "tui.autocomplete.accept",
        "tui.autocomplete.acceptSubmit",
        "tui.autocomplete.cancel",
        "app.pageUp",
        "app.pageDown",
    ];
    let doc = format!(
        "{{{}}}",
        invented
            .iter()
            .map(|id| format!("\"{id}\": \"f5\""))
            .collect::<Vec<_>>()
            .join(",")
    );
    let mut app = crate::App::new(
        ratatui::backend::TestBackend::new(80, 24),
        crate::UiTheme::dark(),
    )
    .unwrap();
    let before = app.effective_keybindings();
    let issues = app.load_keybindings_json(&doc).unwrap();
    assert!(issues.is_empty(), "{issues:?}");
    assert_eq!(app.effective_keybindings(), before);
    let mut ed = crate::InputEditor::new();
    ed.merge_keybindings_json(&doc).unwrap();
    assert_eq!(
        ed.keymap_ref()
            .action_for(&key(KeyCode::F(5), KeyModifiers::NONE)),
        None
    );
    // The autocomplete popup is not in `effective_keybindings`, so drive it: a former
    // `tui.autocomplete.accept` rebind must not make F5 accept the open completion.
    let mut ed = crate::InputEditor::new();
    ed.merge_keybindings_json(r#"{ "tui.autocomplete.accept": "f5" }"#)
        .unwrap();
    for c in "/sett".chars() {
        ed.handle_key(&key(KeyCode::Char(c), KeyModifiers::NONE));
    }
    assert!(ed.autocomplete_open());
    ed.handle_key(&key(KeyCode::F(5), KeyModifiers::NONE));
    assert_eq!(ed.text(), "/sett");
}

/// **TUI-065 / TUI-066 `Verify`.** Every id the live keymaps publish is one of pi's — so no cyrup-only
/// id can reach `/hotkeys`' source or EXT-039's extension-conflict gate, and the census of invented
/// ids is empty rather than tracked.
#[test]
fn every_published_binding_id_is_a_pi_id() {
    let app = crate::App::new(
        ratatui::backend::TestBackend::new(80, 24),
        crate::UiTheme::dark(),
    )
    .unwrap();
    for (id, _) in app.effective_keybindings() {
        assert!(PI_IDS.contains(&id.as_str()), "{id} is not a pi v0.87.1 id");
    }
}

/// **TUI-066.** The key-spec words pi's `KeyId` has no name for are not key specs: `ModifierName`
/// is exactly `ctrl | shift | alt | super` (`keys.ts:142` @v0.87.1) and `SpecialKey` has no
/// `backtab`, `del`, `ins`, `pgup` or `pgdn` (`:109-139`). A `SUPER` key labels as `super`, the
/// word pi's own id uses, so the label reads back.
#[test]
fn key_specs_use_only_pis_words() {
    for spec in [
        "control+c",
        "option+b",
        "meta+b",
        "cmd+k",
        "command+k",
        "backtab",
        "del",
        "ins",
        "pgup",
        "pgdn",
    ] {
        assert!(Key::parse(spec).is_err(), "{spec} must not parse");
    }
    let super_k = Key::parse("super+k").unwrap();
    assert_eq!(super_k.label(), "super+k");
    assert_eq!(Key::parse(&super_k.label()).unwrap(), super_k);
}

/// pi's `shift+tab` matches every report of the key — legacy `CSI Z`, Kitty `CSI 9;2u` and
/// modifyOtherKeys (`keys.ts:862-868` @v0.87.1). crossterm hands cyrup `BackTab` (with or without
/// `SHIFT`) or `Tab`+`SHIFT` for those, and one `shift+tab` spec — the only way to write the key now
/// that `backtab` is not a spec word — matches all three, while plain `tab` matches none of them.
#[test]
fn a_shift_tab_spec_matches_every_backtab_report() {
    let shift_tab = Key::parse("shift+tab").unwrap();
    let tab = Key::parse("tab").unwrap();
    for ev in [
        key(KeyCode::BackTab, KeyModifiers::NONE),
        key(KeyCode::BackTab, KeyModifiers::SHIFT),
        key(KeyCode::Tab, KeyModifiers::SHIFT),
    ] {
        assert!(shift_tab.matches(&ev), "{ev:?}");
        assert!(!tab.matches(&ev), "{ev:?}");
    }
    let mut km = Keymap::default();
    km.merge_json(r#"{ "app.thinking.cycle": "shift+tab" }"#)
        .unwrap();
    assert_eq!(
        km.action_for(&key(KeyCode::BackTab, KeyModifiers::NONE)),
        Some(Action::ThinkingCycle)
    );
}

/// A `tui.editor.*` rebind actually takes effect through `merge_json`, end to end.
#[test]
fn a_tui_editor_id_rebinds_the_live_editor_map() {
    let mut ek = EditorKeymap::default();
    ek.merge_json(r#"{"tui.editor.cursorWordLeft": "alt+h"}"#)
        .unwrap();
    assert_eq!(
        ek.action_for(&key(KeyCode::Char('h'), KeyModifiers::ALT)),
        Some(EditorAction::CursorWordLeft)
    );
}

/// TUI-028 — the autocomplete popup resolves through pi's `tui.select.*` / `tui.input.tab`, not
/// through an invented `tui.autocomplete.*` family. Upstream has no such family at all: the popup
/// reuses the select actions (`packages/tui/src/components/editor.ts:664-712` @v0.83.0). Rebinding
/// `tui.select.up` used to move selector highlights but NOT the popup, so one user-visible action
/// needed two different config keys.
#[test]
fn the_autocomplete_popup_resolves_through_pis_select_ids() {
    use crate::AutocompleteAction;
    assert_eq!(
        AutocompleteAction::from_id("tui.select.up"),
        Some(AutocompleteAction::Previous)
    );
    assert_eq!(
        AutocompleteAction::from_id("tui.select.down"),
        Some(AutocompleteAction::Next)
    );
    assert_eq!(
        AutocompleteAction::from_id("tui.input.tab"),
        Some(AutocompleteAction::Accept)
    );
    assert_eq!(
        AutocompleteAction::from_id("tui.select.confirm"),
        Some(AutocompleteAction::AcceptSubmit)
    );
    assert_eq!(
        AutocompleteAction::from_id("tui.select.cancel"),
        Some(AutocompleteAction::Cancel)
    );
    assert_eq!(
        AutocompleteAction::from_id("tui.autocomplete.previous"),
        None
    );
}

/// TUI-035 — `tui.editor.historyPrevious` / `historyNext`, added in the `v0.83.0..v0.84.1` window
/// (`packages/tui/src/keybindings.ts:11-12`, `:68-75` @v0.84.1; absent from `v0.83.0`). Default
/// `defaultKeys: []`, so nothing is bound until the user says so.
#[test]
fn the_history_ids_resolve_and_are_unbound_by_default() {
    assert_eq!(
        EditorAction::from_id("tui.editor.historyPrevious"),
        Some(EditorAction::HistoryPrevious)
    );
    assert_eq!(
        EditorAction::from_id("tui.editor.historyNext"),
        Some(EditorAction::HistoryNext)
    );
    let ek = EditorKeymap::default();
    for code in [KeyCode::Char('p'), KeyCode::Char('n')] {
        assert!(
            !matches!(
                ek.action_for(&key(code, KeyModifiers::CONTROL)),
                Some(EditorAction::HistoryPrevious) | Some(EditorAction::HistoryNext)
            ),
            "pi's defaults are empty for the history actions"
        );
    }
}

/// The dedicated history actions browse UNCONDITIONALLY, not only at a buffer edge — upstream's
/// comment is "Dedicated history actions always browse entries instead of moving the cursor"
/// (`packages/tui/src/components/editor.ts:766-777` @v0.84.1), and the two arms sit ahead of the
/// cursor-movement block. RED at HEAD: `EditorAction` had no history variants at all, so a user who
/// wanted shell-style recall on ctrl+p/ctrl+n, or Up/Down to be pure caret motion, had no way to
/// say so.
#[test]
fn a_bound_history_action_recalls_from_the_middle_of_a_multi_line_buffer() {
    use crate::{EditorOutcome, InputEditor};
    let mut ed = InputEditor::new();
    ed.push_history("earlier prompt");
    ed.merge_keybindings_json(r#"{"tui.editor.historyPrevious": "ctrl+p"}"#)
        .unwrap();
    // A two-line buffer with the caret on the SECOND line: Up would move the caret, not recall.
    ed.set_text("one\ntwo");
    let out = ed.handle_key(&key(KeyCode::Char('p'), KeyModifiers::CONTROL));
    assert!(matches!(out, EditorOutcome::Edited));
    assert_eq!(
        ed.text(),
        "earlier prompt",
        "the history action must browse regardless of caret"
    );
}

/// TUI-051 — `/reload` must actually re-read `<agent_dir>/keybindings.json`, and must RESTORE the
/// default for an entry the user deleted.
///
/// RED at HEAD: `grep -rn load_keybindings_json crates | grep -v /tests/` returned exactly two
/// lines — the definition and one boot-path call in `crates/cyrup/src/main.rs` — so nothing
/// re-read the file, while both the command's own description (`commands.rs`) and the handler's
/// in-source comment claimed it did. Pi calls `this.keybindings.reload()` inside
/// `handleReloadCommand` (`interactive-mode.ts:5386` @v0.83.0) → `loadFromFile` → `rebuild()`,
/// which REPLACES rather than merges: `userKeys === undefined ? normalizeKeys(defaultKeys) :
/// normalizeKeys(userKeys)` (`packages/tui/src/keybindings.ts:187-191`). cyrup's merge-only path
/// could never un-bind.
#[test]
fn reload_rereads_the_file_and_restores_a_deleted_entrys_default() {
    use crate::{App, UiTheme};
    use ratatui::backend::TestBackend;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("keybindings.json");
    let mut app = App::new(TestBackend::new(40, 10), UiTheme::dark()).unwrap();

    std::fs::write(&path, r#"{"app.tools.expand": "ctrl+e"}"#).unwrap();
    app.reload_keybindings_from(dir.path()).unwrap();
    assert_eq!(
        app.state()
            .keymap
            .action_for(&key(KeyCode::Char('e'), KeyModifiers::CONTROL)),
        Some(Action::ToolsExpand)
    );

    // Rewrite the file: the new chord is live and the old one is gone.
    std::fs::write(&path, r#"{"app.tools.expand": "ctrl+y"}"#).unwrap();
    app.reload_keybindings_from(dir.path()).unwrap();
    assert_eq!(
        app.state()
            .keymap
            .action_for(&key(KeyCode::Char('y'), KeyModifiers::CONTROL)),
        Some(Action::ToolsExpand)
    );
    assert_ne!(
        app.state()
            .keymap
            .action_for(&key(KeyCode::Char('e'), KeyModifiers::CONTROL)),
        Some(Action::ToolsExpand),
        "the previous user chord must not survive"
    );

    // Delete the entry entirely: the STOCK default comes back (`keybindings.ts:187-191`).
    std::fs::write(&path, "{}").unwrap();
    app.reload_keybindings_from(dir.path()).unwrap();
    assert_eq!(
        app.state()
            .keymap
            .action_for(&key(KeyCode::Char('o'), KeyModifiers::CONTROL)),
        Some(Action::ToolsExpand),
        "a removed entry must fall back to its default, not keep its last user chord"
    );
}

/// A missing file is not an error — it means "no user bindings" (pi's `loadFromFile` returns `{}`).
#[test]
fn reload_with_no_keybindings_file_leaves_the_defaults_in_place() {
    use crate::{App, UiTheme};
    use ratatui::backend::TestBackend;
    let dir = tempfile::tempdir().unwrap();
    let mut app = App::new(TestBackend::new(40, 10), UiTheme::dark()).unwrap();
    app.reload_keybindings_from(dir.path())
        .expect("a missing file is not an error");
    assert_eq!(
        app.state()
            .keymap
            .action_for(&key(KeyCode::Char('o'), KeyModifiers::CONTROL)),
        Some(Action::ToolsExpand)
    );
}

/// CFG-048 read half — Pi applies `migrateKeybindingsConfig` on EVERY read
/// (`core/keybindings.ts:366`, inside `loadFromFile`), not only from `runMigrations`. A legacy id
/// must therefore bind from a document that has never been through the on-disk migration.
///
/// RED before this pass: `keybindings_object` handed the raw map straight to the entry loop and
/// `Action::from_id("interrupt")` is `None`, so the entry was dropped with no diagnostic and the
/// default (Esc) stayed bound — a pi-migrant's whole keybindings file was silently inert.
#[test]
fn legacy_keybinding_ids_bind_at_read_time_without_an_on_disk_migration() {
    let mut km = Keymap::default();
    km.merge_json(r#"{ "interrupt": "ctrl+q" }"#).unwrap();
    assert_eq!(
        km.action_for(&key(KeyCode::Char('q'), KeyModifiers::CONTROL)),
        Some(Action::Interrupt)
    );
    // A rebind moves the key, so the default must be gone — this is what proves the entry was
    // APPLIED rather than merely not-erroring (the vacuous-pass guard).
    assert_eq!(km.action_for(&key(KeyCode::Esc, KeyModifiers::NONE)), None);

    // The renamed target is what the migration table names, so a `tui.*`-namespaced legacy id lands
    // in the editor map through the same shared parse.
    //
    // The chord is `ctrl+p` — deliberately one NO stock editor binding claims. This assertion was
    // first written with `ctrl+y`, which is `tui.editor.yank`'s own default
    // (`packages/tui/src/keybindings.ts` @v0.83.0, ported at `EditorKeymap::default`), and pi does
    // NOT hand a user-rebound id priority over a default that already claims the chord: its editor
    // resolves by asking each binding id in `handleInput` source order, and
    // `kb.matches(data, "tui.editor.yank")` is asked at `packages/tui/src/components/editor.ts:758`
    // — four lines BEFORE `"tui.editor.yankPop"` at `:762`. So upstream yanks, and the migration
    // half being tested here is invisible on that chord. A collision-free chord is what actually
    // isolates the rename.
    let mut ek = EditorKeymap::default();
    ek.merge_json(r#"{ "yankPop": "ctrl+p" }"#).unwrap();
    assert_eq!(
        ek.action_for(&key(KeyCode::Char('p'), KeyModifiers::CONTROL)),
        Some(EditorAction::YankPop)
    );
    // Same vacuous-pass guard as above: `yankPop`'s stock `alt+y` must be GONE, which is what
    // proves the migrated entry was applied rather than merely appended alongside the default.
    assert_eq!(
        ek.action_for(&key(KeyCode::Char('y'), KeyModifiers::ALT)),
        None
    );

    // And pin the shadowing itself, so the agreement with upstream above is a fact of this suite
    // rather than a coincidence of `EditorKeymap`'s vector order: rebinding `yankPop` onto `yank`'s
    // default chord leaves the chord yanking, exactly as `editor.ts:758` before `:762` does.
    let mut shadowed = EditorKeymap::default();
    shadowed.merge_json(r#"{ "yankPop": "ctrl+y" }"#).unwrap();
    assert_eq!(
        shadowed.action_for(&key(KeyCode::Char('y'), KeyModifiers::CONTROL)),
        Some(EditorAction::Yank)
    );
}

/// `core/keybindings.ts:302-305` — when both spellings are present the MODERN entry wins and the
/// legacy one is discarded.
///
/// This is the rule that makes the read-time rename safe rather than merely useful: once a legacy id
/// is renamed, both entries target ONE binding id, and something has to decide. Plain renaming would
/// hand that to `serde_json::Map`'s (alphabetical) iteration order — a coin flip on the id spelling,
/// not on the user's intent. `migrate_keybindings_config` drops the legacy entry instead, so the
/// winner is pi's regardless of how the document was written or how the map iterates.
#[test]
fn a_modern_id_beats_its_legacy_twin_regardless_of_map_order() {
    let mut km = Keymap::default();
    km.merge_json(r#"{ "interrupt": "ctrl+w", "app.interrupt": "ctrl+e" }"#)
        .unwrap();
    assert_eq!(
        km.action_for(&key(KeyCode::Char('e'), KeyModifiers::CONTROL)),
        Some(Action::Interrupt)
    );
    assert_eq!(
        km.action_for(&key(KeyCode::Char('w'), KeyModifiers::CONTROL)),
        None
    );
}

// ---- CFG-103: an entry with an invalid key keeps the action's default --------------------------

/// CFG-103 Verify, clause 1 — **non-regression guard, passes at HEAD `4fa902b0` too.**
/// `app.session.tree`'s default is UNBOUND (`"app.session.tree": { defaultKeys: [] }`,
/// `core/keybindings.ts:80` @f1b2e77f5), so "dropping the bad key and binding nothing" and "keeping
/// the default" are the same map: this clause cannot tell the old rule from pi's. It pins the issue
/// count and the default; the per-keymap tests below are the ones that are red without the fix.
#[test]
fn cfg103_a_single_invalid_key_leaves_the_action_on_its_default_and_is_reported() {
    let default = Keymap::default();
    let mut km = Keymap::default();
    let issues = km
        .merge_json(r#"{"app.session.tree":"ctrl+nope"}"#)
        .unwrap();
    assert_eq!(issues.len(), 1, "{issues:?}");
    assert_eq!(issues[0].id, "app.session.tree");
    assert_eq!(
        km.keys_for(Action::SessionTree),
        default.keys_for(Action::SessionTree)
    );
    assert_eq!(format!("{km:?}"), format!("{default:?}"));
}

/// CFG-103 Verify, clause 2 — **non-regression guard, passes at HEAD `4fa902b0` too.**
/// `app.model.select`'s default IS `ctrl+l` (`core/keybindings.ts:49` @f1b2e77f5), so the old
/// drop-one rule's survivor `[ctrl+l]` is behaviourally the default. The red form of this clause
/// is [`cfg103_keymap_typo_entry_keeps_the_default`], which uses a non-default good key.
#[test]
fn cfg103_a_typo_in_a_list_leaves_the_default_not_the_survivors() {
    let default = Keymap::default();
    let mut km = Keymap::default();
    let issues = km
        .merge_json(r#"{"app.model.select":["ctrl+l","ctrl+nope"]}"#)
        .unwrap();
    assert_eq!(issues.len(), 1, "{issues:?}");
    assert_eq!(
        km.keys_for(Action::ModelSelect),
        default.keys_for(Action::ModelSelect)
    );
}

/// CFG-103 Verify, clause 3. `"Ctrl+L"` is RED at HEAD `4fa902b0`: `Key::parse` lowercases (pi's
/// runtime `parseKeyId` does too), but `KeyIdSchema` (`core/key-id-schema.ts:10-15` @f1b2e77f5)
/// is lowercase-only and `toKeybindingsConfig` checks it before anything is parsed, so pi drops the
/// entry. `"ctrl+ctrl+x"` is a **non-regression guard**: TUI-177 already rejects a repeated
/// modifier in `Key::parse`. Both entries keep their defaults.
#[test]
fn cfg103_schema_invalid_spellings_are_reported_and_keep_the_default() {
    let default = Keymap::default();
    for (doc, id) in [
        (r#"{"app.exit":"Ctrl+L"}"#, "app.exit"),
        (r#"{"app.exit":"ctrl+ctrl+x"}"#, "app.exit"),
    ] {
        let mut km = Keymap::default();
        let issues = km.merge_json(doc).unwrap();
        assert_eq!(issues.len(), 1, "{doc}: {issues:?}");
        assert_eq!(issues[0].id, id, "{doc}");
        assert_eq!(format!("{km:?}"), format!("{default:?}"), "{doc}");
    }
}

/// CFG-103 — every spelling `KeyIdSchema` rejects but `Key::parse` accepted at HEAD `4fa902b0`
/// (established by probe, not taken from the row): an uppercase modifier or key, the lowercase
/// `pageup` (the schema's base-key list is `Object.values(Key)`, which spells `pageUp`), a
/// zero-padded `f01`, a non-ASCII character and the two ASCII characters outside the schema's
/// `[a-z0-9]` + `SYMBOL_KEYS` set (`"` and a literal space). RED at HEAD: each bound its key.
#[test]
fn cfg103_every_spelling_the_schema_rejects_is_reported() {
    let default = Keymap::default();
    for spec in [
        "Ctrl+L", "CTRL+l", "ctrl+L", "Escape", "F5", "pageup", "PAGEUP", "f01", "é", "ctrl+é",
        "\\\"", " ",
    ] {
        let doc = format!(r#"{{"app.exit":"{spec}"}}"#);
        let mut km = Keymap::default();
        let issues = km.merge_json(&doc).unwrap();
        assert_eq!(issues.len(), 1, "{doc}: {issues:?}");
        assert_eq!(format!("{km:?}"), format!("{default:?}"), "{doc}");
    }
    // The schema's own spellings still bind: camelCase `pageUp`, four distinct modifiers, `+`.
    for spec in [
        "pageUp",
        "ctrl+shift+alt+super+x",
        "ctrl++",
        "+",
        "f12",
        "\\\\",
        "`",
    ] {
        let doc = format!(r#"{{"app.exit":"{spec}"}}"#);
        let mut km = Keymap::default();
        assert_eq!(km.merge_json(&doc).unwrap(), Vec::new(), "{doc}");
        assert_ne!(format!("{km:?}"), format!("{default:?}"), "{doc}");
    }
}

/// CFG-103 Verify, clause 4 — **non-regression guard, passes at HEAD `4fa902b0` too** (`$schema`
/// is no action id, so `from_id` skips it). pi: `if (key === "$schema") continue;`
/// (`core/keybindings.ts:272` @f1b2e77f5).
#[test]
fn cfg103_a_schema_key_is_no_issue() {
    let mut km = Keymap::default();
    let issues = km
        .merge_json(
            r#"{"$schema":"https://example.invalid/keybindings.schema.json","app.exit":"ctrl+q"}"#,
        )
        .unwrap();
    assert_eq!(issues, Vec::new());
    assert_eq!(
        km.action_for(&key(KeyCode::Char('q'), KeyModifiers::CONTROL)),
        Some(Action::Quit)
    );
}

/// CFG-103, one test per keymap type: `[<a valid non-default key>, "ctrl+nope"]` must leave the
/// WHOLE map exactly as it was (compared through `Debug`, so binding order counts too), and
/// report one issue. Each test first proves the good key alone WOULD change the map, so the
/// assertion cannot pass vacuously. RED at HEAD `4fa902b0` for all nine: the old rule dropped only
/// `ctrl+nope` and bound the good key.
macro_rules! cfg103_typo_keeps_default {
    ($name:ident, $ty:ty, $id:literal, $good:literal) => {
        #[test]
        fn $name() {
            let default = <$ty>::default();
            let mut rebound = <$ty>::default();
            let good = format!(r#"{{"{}": "{}"}}"#, $id, $good);
            assert_eq!(rebound.merge_json(&good).unwrap(), Vec::new());
            assert_ne!(
                format!("{rebound:?}"),
                format!("{default:?}"),
                "{good} must change the map, or the test below proves nothing"
            );

            let mut km = <$ty>::default();
            let typo = format!(r#"{{"{}": ["{}", "ctrl+nope"]}}"#, $id, $good);
            let issues = km.merge_json(&typo).unwrap();
            assert_eq!(issues.len(), 1, "{typo}: {issues:?}");
            assert_eq!(issues[0].id, $id);
            assert_eq!(
                format!("{km:?}"),
                format!("{default:?}"),
                "{typo} must leave the action on its default"
            );
        }
    };
}

cfg103_typo_keeps_default!(
    cfg103_keymap_typo_entry_keeps_the_default,
    crate::Keymap,
    "app.model.select",
    "ctrl+q"
);
cfg103_typo_keeps_default!(
    cfg103_editor_keymap_typo_entry_keeps_the_default,
    crate::EditorKeymap,
    "tui.editor.cursorLeft",
    "ctrl+q"
);
cfg103_typo_keeps_default!(
    cfg103_select_keymap_typo_entry_keeps_the_default,
    crate::SelectKeymap,
    "tui.select.up",
    "ctrl+q"
);
cfg103_typo_keeps_default!(
    cfg103_tree_keymap_typo_entry_keeps_the_default,
    crate::TreeKeymap,
    "app.tree.foldOrUp",
    "ctrl+q"
);
cfg103_typo_keeps_default!(
    cfg103_models_keymap_typo_entry_keeps_the_default,
    crate::ModelsKeymap,
    "app.models.save",
    "ctrl+q"
);
cfg103_typo_keeps_default!(
    cfg103_session_keymap_typo_entry_keeps_the_default,
    crate::SessionKeymap,
    "app.session.toggleSort",
    "ctrl+q"
);
cfg103_typo_keeps_default!(
    cfg103_thinking_keymap_typo_entry_keeps_the_default,
    crate::ThinkingKeymap,
    "app.thinking.save",
    "ctrl+q"
);
cfg103_typo_keeps_default!(
    cfg103_alt_screen_keymap_typo_entry_keeps_the_default,
    crate::AltScreenKeymap,
    "tui.altScreen.pageUp",
    "ctrl+q"
);
cfg103_typo_keeps_default!(
    cfg103_autocomplete_keymap_typo_entry_keeps_the_default,
    crate::AutocompleteKeymap,
    "tui.select.down",
    "ctrl+q"
);
