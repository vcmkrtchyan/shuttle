// Shuttle, a desktop SSH client.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod files;
mod ssh;
mod sshconfig;
mod stats;
mod store;
mod terminal;
mod ui;

use std::borrow::Cow;
use std::io::Write as _;
use std::sync::OnceLock;

use gpui_kit::component::{Theme, ThemeMode, TitleBar};
use gpui_kit::*;

use ui::tokens as t;

static MONO_FONT: &[u8] = include_bytes!("../assets/fonts/CascadiaMono.ttf");

/// Tokio runs on its own threads; the UI thread never blocks on it.
pub fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("ssh-worker")
            .enable_all()
            .build()
            .expect("start tokio runtime")
    })
}

/// Write panics to crash.log in the data folder. The message and location
/// only: no state, so no secrets.
fn install_crash_log() {
    let path = store::data_dir().join("crash.log");
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            let when = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let msg = info
                .payload()
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| info.payload().downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "panic".into());
            let loc = info.location().map(|l| format!("{}:{}", l.file(), l.line())).unwrap_or_default();
            let thread = std::thread::current().name().unwrap_or("?").to_string();
            let _ = writeln!(f, "[{when}] thread '{thread}' panicked at {loc}: {msg}");
        }
        default(info);
    }));
}

fn apply_theme(cx: &mut App) {
    Theme::change(ThemeMode::Dark, None, cx);
    let theme = Theme::global_mut(cx);
    theme.font_family = t::UI_FONT.into();
    theme.mono_font_family = t::MONO_FONT.into();
    theme.radius = t::RADIUS_SM;
    theme.radius_lg = t::RADIUS;
    let col = &mut theme.colors;
    col.background = t::hsla(t::BG_APP);
    col.foreground = t::hsla(t::TEXT);
    col.muted_foreground = t::hsla(t::TEXT_MUTED);
    col.border = t::hsla(t::HAIRLINE);
    col.input = t::hsla(t::HAIRLINE);
    col.ring = t::hsla(t::ACCENT);
    col.caret = t::hsla(t::ACCENT);
    col.selection = t::hsla(t::TERM_SELECTION);
    col.primary = t::hsla(t::ACCENT);
    col.primary_hover = t::hsla(0x93adff);
    col.primary_active = t::hsla(0x6a8bf0);
    col.primary_foreground = t::hsla(0x0b0d12);
    col.button_primary = t::hsla(t::ACCENT);
    col.button_primary_hover = t::hsla(0x93adff);
    col.button_primary_active = t::hsla(0x6a8bf0);
    col.button_primary_foreground = t::hsla(0x0b0d12);
    col.secondary = t::hsla(t::BG_ELEVATED);
    col.secondary_hover = t::hsla(t::BG_HOVER);
    col.secondary_active = t::hsla(t::BG_ACTIVE);
    col.secondary_foreground = t::hsla(t::TEXT);
    col.accent = t::hsla(t::BG_HOVER);
    col.accent_foreground = t::hsla(t::TEXT);
    col.popover = t::hsla(t::BG_ELEVATED);
    col.popover_foreground = t::hsla(t::TEXT);
    // The window's close button turns red on hover, with a white X.
    col.danger = t::hsla(0xc42b1c);
    col.danger_hover = t::hsla(0xc42b1c);
    col.danger_active = t::hsla(0xa52314);
    col.danger_foreground = t::hsla(0xffffff);
    col.title_bar = t::hsla(t::BG_APP);
    col.title_bar_border = t::hsla(t::BG_APP);
    col.window_border = t::hsla(t::HAIRLINE);
    col.scrollbar = t::hsla(t::BG_SIDEBAR);
    col.scrollbar_thumb = t::hsla(t::BG_ACTIVE);
    col.scrollbar_thumb_hover = t::hsla(t::TEXT_FAINT);
    // The library paints buttons from `tokens`, a second copy of the colours
    // that the edits above do not reach. Its own hover colours all but vanish
    // on our surfaces. See-through white lightens any of them; borderless
    // buttons use it at half strength.
    theme.tokens.accent = gpui_kit::white().opacity(0.16).into();
    theme.tokens.button_hover = gpui_kit::white().opacity(0.14).into();
    theme.tokens.button_primary_hover = t::hsla(0xd9dde6).into();
}

gpui_kit::assets::icon_assets!(ExtraIcons, [House]);

/// The component library's icons, plus the few it does not bundle and the
/// app's logo.
struct AppAssets;

impl gpui_kit::AssetSource for AppAssets {
    fn load(&self, path: &str) -> gpui_kit::Result<Option<Cow<'static, [u8]>>> {
        if path == ui::LOGO {
            return Ok(Some(Cow::Borrowed(include_bytes!("../assets/logo/logo.svg"))));
        }
        match gpui_kit::assets::Assets.load(path) {
            Ok(Some(data)) => Ok(Some(data)),
            _ => ExtraIcons.load(path),
        }
    }
    fn list(&self, path: &str) -> gpui_kit::Result<Vec<gpui_kit::SharedString>> {
        gpui_kit::assets::Assets.list(path)
    }
}

fn main() {
    install_crash_log();
    runtime();

    let db_path = store::data_dir().join("data.db");
    store::import_earlier_data(&db_path);
    // Opening the database runs its migrations.
    if let Err(e) = store::Store::open(db_path.clone()) {
        eprintln!("could not open database: {e}");
    }

    // The bundled icons (window buttons and others) draw blank without this.
    let app = gpui_kit::application().with_assets(AppAssets).with_quit_mode(QuitMode::LastWindowClosed);
    app.run(move |cx| {
        gpui_kit::init(cx);
        ui::init(cx);
        let _ = cx.text_system().add_fonts(vec![Cow::Borrowed(MONO_FONT)]);
        apply_theme(cx);

        let bounds = Bounds::centered(None, size(px(1280.), px(800.)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_min_size: Some(size(px(640.), px(400.))),
            // Linux desktops match the window to its launcher by this.
            app_id: Some("shuttle".into()),
            ..TitleBar::window_options()
        };
        gpui_kit::open_window(options, cx, move |window, cx| {
            window.set_window_title("Shuttle");
            cx.new(|cx| {
                let mut app = ui::app::AppView::new(db_path, sshconfig::ssh_dir(), window, cx);
                app.watch_config(cx);
                app.start_health(cx);
                if let Ok(names) = std::env::var("SHUTTLE_OPEN") {
                    app.open_named(&names, window, cx);
                }
                app
            })
        })
        .detach_and_log_err(cx);
    });
}
