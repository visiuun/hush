//! Notification-area icon with quick profile switching, boost and pause.

use super::icon_draw::logo_rgba;
use hushcore::engine::Snapshot;
use tray_icon::menu::{CheckMenuItem, Menu, MenuId, MenuItem, PredefinedMenuItem, Submenu};
use std::sync::atomic::{AtomicIsize, Ordering};
use tray_icon::menu::ContextMenu;
use tray_icon::{TrayIcon, TrayIconBuilder};
use windows::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, HMENU, PostMessageW, SetForegroundWindow, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_RIGHTALIGN, TPM_RIGHTBUTTON, TPM_TOPALIGN,
    TrackPopupMenu, WM_NULL,
};

/// The tray's hidden window and its menu, for [`popup`] (called from the tray event handler).
static WINDOW: AtomicIsize = AtomicIsize::new(0);
static MENU: AtomicIsize = AtomicIsize::new(0);

/// Opens the tray menu inside the work area. The tray library opens it with its bottom at the
/// cursor, which sits on the taskbar, and the taskbar can then cover the last items.
pub fn popup() {
    let (window, menu) = (WINDOW.load(Ordering::Acquire), MENU.load(Ordering::Acquire));
    if window == 0 || menu == 0 {
        return;
    }
    unsafe {
        let mut pt = POINT::default();
        if GetCursorPos(&mut pt).is_err() {
            return;
        }
        let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        let work = if GetMonitorInfoW(MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST), &mut mi).as_bool() { Some(mi.rcWork) } else { None };
        let (mut x, mut y, mut flags) = (pt.x, pt.y, TPM_BOTTOMALIGN | TPM_LEFTALIGN);
        if let Some(w) = work {
            if pt.y >= w.bottom {
                y = w.bottom;
            } else if pt.y < w.top {
                (y, flags) = (w.top, TPM_TOPALIGN | TPM_LEFTALIGN);
            } else if pt.x >= w.right {
                (x, flags) = (w.right, TPM_BOTTOMALIGN | TPM_RIGHTALIGN);
            } else if pt.x < w.left {
                x = w.left;
            }
        }
        let hwnd = HWND(window as _);
        // Foreground first, or the menu doesn't close on a click elsewhere.
        let _ = SetForegroundWindow(hwnd);
        let _ = TrackPopupMenu(HMENU(menu as _), flags | TPM_RIGHTBUTTON, x, y, None, hwnd, None);
        // The shell docs ask for a benign message afterwards to finish the task switch.
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
    }
}

pub struct Tray {
    icon: TrayIcon,
    pub open: MenuItem,
    pub auto: CheckMenuItem,
    pub profiles: Vec<(String, CheckMenuItem)>,
    pub boost: MenuItem,
    pub pause: CheckMenuItem,
    pub exit: MenuItem,
    profile_names: Vec<String>,
    tooltip: String,
}

pub enum Action {
    Open,
    Profile(Option<String>),
    Boost,
    Pause,
    Exit,
}

impl Tray {
    pub fn build(profiles: &[String]) -> Option<Self> {
        let open = MenuItem::new("Open Hush", true, None);
        let auto = CheckMenuItem::new("Automatic", true, true, None);
        let items: Vec<(String, CheckMenuItem)> = profiles.iter().map(|p| (p.clone(), CheckMenuItem::new(p, true, false, None))).collect();
        let sub = Submenu::new("Profile", true);
        sub.append(&auto).ok()?;
        sub.append(&PredefinedMenuItem::separator()).ok()?;
        for (_, it) in &items {
            sub.append(it).ok()?;
        }
        let boost = MenuItem::new("Boost 60 s", true, None);
        let pause = CheckMenuItem::new("Pause (firmware / driver)", true, false, None);
        let exit = MenuItem::new("Exit Hush", true, None);
        let menu = Menu::new();
        menu.append_items(&[&open, &PredefinedMenuItem::separator(), &sub, &boost, &pause, &PredefinedMenuItem::separator(), &exit]).ok()?;
        MENU.store(menu.hpopupmenu(), Ordering::Release);
        let icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_menu_on_right_click(false)
            .with_tooltip("Hush")
            .with_icon(tray_icon::Icon::from_rgba(logo_rgba(32), 32, 32).ok()?)
            .with_menu_on_left_click(false)
            .build()
            .ok()?;
        WINDOW.store(icon.window_handle() as isize, Ordering::Release);
        Some(Self { icon, open, auto, profiles: items, boost, pause, exit, profile_names: profiles.to_vec(), tooltip: String::new() })
    }

    pub fn needs_rebuild(&self, profiles: &[String]) -> bool {
        self.profile_names != profiles
    }

    pub fn action(&self, id: &MenuId) -> Option<Action> {
        if id == self.open.id() {
            return Some(Action::Open);
        }
        if id == self.auto.id() {
            return Some(Action::Profile(None));
        }
        if let Some((n, _)) = self.profiles.iter().find(|(_, it)| it.id() == id) {
            return Some(Action::Profile(Some(n.clone())));
        }
        if id == self.boost.id() {
            return Some(Action::Boost);
        }
        if id == self.pause.id() {
            return Some(Action::Pause);
        }
        if id == self.exit.id() {
            return Some(Action::Exit);
        }
        None
    }

    pub fn sync(&mut self, s: &Snapshot) {
        self.auto.set_checked(s.pinned_profile.is_none());
        for (n, it) in &self.profiles {
            it.set_checked(*n == s.profile);
        }
        self.pause.set_checked(s.paused);
        self.boost.set_text(if s.boost_left.is_some() { "Cancel boost" } else { "Boost 60 s" });
        let t = |id: &str| s.sensor(id).map(|x| format!("{:.0}°", x.value)).unwrap_or_else(|| "–".into());
        let tip = format!("Hush · {}\nCPU {}  GPU {}", s.profile, t("cpu"), t("gpu"));
        if tip != self.tooltip {
            let _ = self.icon.set_tooltip(Some(&tip));
            self.tooltip = tip;
        }
    }
}
