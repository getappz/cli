use craft_theme::Mode;
use craft_ui_shell::{runtime::env::Env, style::rgba_color};
use eframe::egui;

use craft_ui_shell::runtime::env::RootEnv;
use std::sync::{Arc, LazyLock};

// The native color roles follow T3_CODE_LIGHT_THEME_COLORS and T3_CODE_DARK_THEME_COLORS
// in packages/shared/src/themePalettes.ts; Craft still resolves contrast and component states.
pub fn root(env: RootEnv) -> RootEnv {
    static THEME: LazyLock<Arc<craft_theme::ThemeDef>> = LazyLock::new(|| {
        Arc::new(
            craft_theme::format::parse(include_bytes!("t3-theme.json"))
                .expect("bundled T3 Code theme is valid")
                .theme,
        )
    });
    env.library_theme(Arc::clone(&THEME))
}

/// Craft components and embedded egui widgets share a window, including areas without panels.
pub fn paint_root(ui: &mut egui::Ui) {
    let env = Env::of(ui);
    let theme = match env.view().mode() {
        Mode::Light => egui::Theme::Light,
        Mode::Dark => egui::Theme::Dark,
    };
    let colors = &env.tokens.color;
    let background = rgba_color(colors.surface.background);
    let panel = rgba_color(colors.surface.panel);
    let sidebar = rgba_color(colors.surface.chrome);
    let text = rgba_color(colors.text.normal);
    let muted = rgba_color(colors.text.muted);
    let ctx = ui.ctx();
    if ctx.theme() != theme {
        ctx.set_theme(theme);
    }
    let style = ctx.style_of(theme);
    let visuals = &style.visuals;
    if visuals.panel_fill != background
        || visuals.window_fill != panel
        || visuals.faint_bg_color != sidebar
        || visuals.widgets.noninteractive.fg_stroke.color != text
        || visuals.weak_text_color != Some(muted)
    {
        ctx.style_mut_of(theme, |style| {
            let visuals = &mut style.visuals;
            visuals.panel_fill = background;
            visuals.window_fill = panel;
            visuals.faint_bg_color = sidebar;
            visuals.widgets.noninteractive.fg_stroke.color = text;
            visuals.weak_text_color = Some(muted);
        });
    }
    // The root Ui was created before this pass resolved the app's appearance.
    ui.set_style(ctx.style_of(theme));
    ui.painter().rect_filled(ui.max_rect(), 0.0, background);
}
