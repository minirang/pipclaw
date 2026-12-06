//! Notification-area (tray) icon: click to show/hide the window, menu for
//! emergency stop and quit. Lives as long as the app holds `Tray`.

use std::sync::Arc;

use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

pub type Action = Arc<dyn Fn() + Send + Sync>;

/// What the tray triggers; called from the tray's event thread.
pub struct Actions {
    pub toggle: Action,
    pub stop: Action,
    pub quit: Action,
}

pub struct Tray {
    _icon: TrayIcon,
}

/// 32×32 icon: a ring with a dot, in the app's accent color.
fn icon_rgba() -> Vec<u8> {
    let (n, c) = (32usize, 15.5f32);
    let mut px = vec![0u8; n * n * 4];
    for y in 0..n {
        for x in 0..n {
            let d = ((x as f32 - c).powi(2) + (y as f32 - c).powi(2)).sqrt();
            // Anti-aliased ring (r 11..14) and dot (r < 5).
            let ring = (1.5 - (d - 12.5).abs()).clamp(0.0, 1.0);
            let dot = (5.0 - d).clamp(0.0, 1.0);
            let a = ring.max(dot);
            let i = (y * n + x) * 4;
            px[i..i + 4].copy_from_slice(&[0x6f, 0x9c, 0xf2, (a * 255.0) as u8]);
        }
    }
    px
}

pub fn install(actions: Actions, tooltip: &str) -> anyhow::Result<Tray> {
    let menu = Menu::new();
    let show = MenuItem::with_id("show", "Show / hide", true, None);
    let stop = MenuItem::with_id("stop", "Emergency stop", true, None);
    let quit = MenuItem::with_id("quit", "Quit", true, None);
    menu.append(&show)?;
    menu.append(&stop)?;
    menu.append(&PredefinedMenuItem::separator())?;
    menu.append(&quit)?;
    let icon = tray_icon::Icon::from_rgba(icon_rgba(), 32, 32)?;
    let tray = TrayIconBuilder::new()
        .with_icon(icon)
        .with_tooltip(tooltip)
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .build()?;
    let Actions { toggle, stop, quit } = actions;
    let t = toggle.clone();
    TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| {
        if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = e {
            t();
        }
    }));
    MenuEvent::set_event_handler(Some(Arc::new(move |e: MenuEvent| {
        if e.id == MenuId::new("show") {
            toggle();
        } else if e.id == MenuId::new("stop") {
            stop();
        } else if e.id == MenuId::new("quit") {
            quit();
        }
    })));
    Ok(Tray { _icon: tray })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icon_is_32x32_rgba_with_transparent_corners() {
        let px = icon_rgba();
        assert_eq!(px.len(), 32 * 32 * 4);
        assert_eq!(px[3], 0, "corner transparent");
        let center = (16 * 32 + 16) * 4;
        assert!(px[center + 3] > 200, "dot opaque");
    }
}
