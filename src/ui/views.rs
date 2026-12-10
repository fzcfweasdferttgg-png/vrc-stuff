//! The window shell: title, the Control/Model catalog/Diagnostics/Settings
//! tab switch, and the active view, with select overlays mounted above the
//! page.

use rune::tok::space;
use rune::{Cx, El, col, el, row, text};
use rune_kit::Kit;

use super::i18n::{self, Strings};
use super::state::{GuiState, Tab};
use super::{catalog, control, diagnostics, settings};

/// The Rune view entry point: reads only the published snapshot and local
/// visual state, and emits intents through handlers.
pub fn view(state: &GuiState, cx: &mut Cx<GuiState>) -> El {
    let kit = rune_theme_opencode::kit(cx.system_dark());
    let strings = i18n::strings(state.snapshot().ui_language);
    let mut layer = Vec::new();
    let body = match state.tab() {
        Tab::Control => control::view(
            state.snapshot(),
            strings,
            kit,
            &mut layer,
            state.open_menu(),
        ),
        Tab::ModelCatalog => catalog::view(state.snapshot(), strings, kit),
        Tab::Diagnostics => diagnostics::view(state.snapshot(), strings, kit, &mut layer),
        Tab::Settings => settings::view(
            state.snapshot(),
            strings,
            kit,
            &mut layer,
            state.open_menu(),
        ),
    };
    let base = col()
        .key("window")
        .w_full()
        .h_full()
        .fill(kit.c.bg_base)
        .padding(space::S3)
        .gap(space::S3)
        .child(header(state, strings, kit))
        .child(body.grow(1.0).min_h(0.0));
    rune_kit::root(base, layer)
}

/// Title on the left, the view tabs on the right.
fn header(state: &GuiState, strings: &Strings, kit: &Kit) -> El {
    row()
        .key("header")
        .h(32.0)
        .center_y()
        .justify_between()
        .child(
            text("Hex VRC")
                .key("title")
                .font(kit.ty.body_medium)
                .color(kit.c.text_base),
        )
        .child(
            row()
                .key("tabs")
                .gap(space::S1)
                .child(tab(
                    kit,
                    "tab-control",
                    strings.tab_control,
                    state.tab() == Tab::Control,
                    |state: &mut GuiState| {
                        state.set_tab(Tab::Control);
                    },
                ))
                .child(tab(
                    kit,
                    "tab-catalog",
                    strings.tab_catalog,
                    state.tab() == Tab::ModelCatalog,
                    |state: &mut GuiState| {
                        state.set_tab(Tab::ModelCatalog);
                    },
                ))
                .child(tab(
                    kit,
                    "tab-diagnostics",
                    strings.tab_diagnostics,
                    state.tab() == Tab::Diagnostics,
                    |state: &mut GuiState| {
                        state.set_tab(Tab::Diagnostics);
                    },
                ))
                .child(tab(
                    kit,
                    "tab-settings",
                    strings.tab_settings,
                    state.tab() == Tab::Settings,
                    |state: &mut GuiState| {
                        state.set_tab(Tab::Settings);
                    },
                )),
        )
}

/// One view tab; the active tab keeps a filled chip and reports `checked`.
fn tab(
    kit: &Kit,
    key: &str,
    label: &str,
    active: bool,
    on_press: impl Fn(&mut GuiState) + 'static,
) -> El {
    el().key(key)
        .role("tab")
        .label(label)
        .checked(active)
        .focusable(true)
        .h(26.0)
        .px(space::S3)
        .center()
        .radius(kit.radius.md)
        .fill(if active {
            kit.c.layer_03
        } else {
            kit.c.bg_base
        })
        .hover(kit.c.hover)
        .press(kit.c.pressed)
        .on_press(on_press)
        .child(
            text(label)
                .key("label")
                .font(kit.ty.ui_medium)
                .color(if active {
                    kit.c.text_base
                } else {
                    kit.c.text_muted
                })
                .a11y_hidden(),
        )
}
