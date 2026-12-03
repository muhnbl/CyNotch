#![allow(unsafe_op_in_unsafe_fn, clippy::too_many_arguments)]

use crate::backdrop;
use crate::composition::DCompHost;
use crate::dcomp_blur::{BlurSpec, CALIBRATED_BLUR_PX};
use crate::font_d2d::{DWriteTextCache, Weight};
use crate::icons::{self, Icon};
use crate::models::{
    Action, AppState, ExpandedSizePreset, HotkeyAction, HotkeyBinding, HoverDwellSpeed, IdleMetric,
    NotchPlacement, NotchSizePreset, NotchStyle, SettingsCategory, ToggleId, TypeScale,
};
use crate::notifications;
use crate::painter_d2d::{D2DResourceCache, Hit, PainterD2D, Rect, fade, lerp_color, rgba, tok};
use crate::renderer::Renderer;
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::{DWMWA_TRANSITIONS_FORCEDISABLED, DwmSetWindowAttribute};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;

const SETTINGS_CLASS_NAME: PCWSTR = w!("CyNotchSettingsClass");
const SETTINGS_WINDOW_NAME: PCWSTR = w!("CyNotch Preferences");
const TIMER_SETTINGS_ANIM_ID: usize = 31;
const WM_MOUSELEAVE_CODE: u32 = 0x02A3;
pub const WM_APP_SETTINGS_REDRAW: u32 = 0x8000 + 21;
pub const WM_APP_SETTINGS_CLOSE: u32 = 0x8000 + 22;
pub const WM_APP_SETTINGS_HIGHRES_TICK: u32 = 0x8000 + 24;

/// Settings-only palette: neutral graphite surfaces (macOS-inspired layout)
/// with the signature CyNotch violet accent. Kept local so the notch keeps its
/// calibrated Obsidian Liquid Glass identity while Preferences reads calm and native.
mod cyno_tk {
    use crate::painter_d2d::rgba;
    use crate::painter_d2d::Color;

    pub fn accent() -> Color { rgba(124, 58, 237, 255) }        // #7C3AED CyNotch violet
    pub fn accent_deep() -> Color { rgba(62, 24, 138, 255) }    // #3E188A deep indigo
    pub fn accent_hi() -> Color { rgba(168, 85, 247, 255) }     // #A855F7 orchid
    pub fn accent_mist() -> Color { rgba(233, 218, 255, 255) }  // #E9DAFF pearlescent
    pub fn shell_top() -> Color { rgba(22, 21, 26, 148) }       // Obsidian, clearly translucent
    pub fn shell_bot() -> Color { rgba(12, 11, 16, 162) }
    pub fn card() -> Color { rgba(26, 25, 31, 132) }
    pub fn well() -> Color { rgba(10, 9, 14, 142) }
    pub fn separator() -> Color { rgba(255, 255, 255, 26) }
    pub fn title() -> Color { rgba(245, 245, 247, 255) }
    pub fn subtitle() -> Color { rgba(161, 161, 166, 255) }
}

/// Flat, quiet grouped-list surface — macOS Settings style. No aurora bloom,
/// no heavy shadow: one neutral fill plus a hairline rim.
fn apple_section_card(p: &mut PainterD2D, x: f32, y: f32, w: f32, h: f32, r: f32) {
    p.rrect(x, y, w, h, r, cyno_tk::card());
    p.rrect_stroke(x, y, w, h, r, 1.0, cyno_tk::separator());
}

const PANE_X: f32 = 240.0;
const PANE_Y: f32 = 80.0;
const PANE_W: f32 = 636.0;
const PANE_H: f32 = 656.0;
const PANE_BLEED: f32 = 12.0;

pub static SETTINGS_HWND: AtomicIsize = AtomicIsize::new(0);
static CLASS_REGISTERED: AtomicBool = AtomicBool::new(false);
static SETTINGS_STATE: Mutex<Option<Arc<Mutex<AppState>>>> = Mutex::new(None);

#[derive(Default)]
struct SettingsUi {
    width: u32,
    height: u32,
    d2d_cache: Option<D2DResourceCache>,
    fonts: Option<DWriteTextCache>,
    hits: Vec<Hit>,
    slot_map: Vec<usize>,
    dragging_scrollbar: bool,
    last_max_scroll: f32,
    dcomp: Option<DCompHost>,
    pointer: Option<(f32, f32)>,
    tracking_mouse: bool,
    hover_idx: Option<usize>,
    drag_origin: Option<(POINT, POINT)>,
    timer_ms: u32,
    last_anim: Option<std::time::Instant>,
}

thread_local! {
    static SETTINGS_UI: RefCell<SettingsUi> = RefCell::new(SettingsUi::default());
}

fn set_settings_state(state: Arc<Mutex<AppState>>) {
    if let Ok(mut slot) = SETTINGS_STATE.lock() {
        *slot = Some(state);
    }
}

fn get_settings_state() -> Option<Arc<Mutex<AppState>>> {
    SETTINGS_STATE.lock().ok().and_then(|slot| slot.clone())
}

pub fn is_open() -> bool {
    SETTINGS_HWND.load(Ordering::Acquire) != 0
}

pub fn post_redraw() {
    let raw = SETTINGS_HWND.load(Ordering::Acquire);
    if raw != 0 {
        unsafe {
            let _ = PostMessageW(
                HWND(raw as *mut std::ffi::c_void),
                WM_APP_SETTINGS_REDRAW,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
}

pub fn close_if_open() {
    let raw = SETTINGS_HWND.load(Ordering::Acquire);
    if raw != 0 {
        unsafe {
            let _ = PostMessageW(
                HWND(raw as *mut std::ffi::c_void),
                WM_APP_SETTINGS_CLOSE,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
}

/// Compute the responsive Settings scale clamped safely to the monitor work
/// area so `X-Large` never overflows smaller laptop displays.
fn effective_settings_scale(hwnd: HWND, desired_scale: f32) -> f32 {
    unsafe {
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let mon = if !hwnd.0.is_null() {
            MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST)
        } else {
            MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY)
        };
        if GetMonitorInfoW(mon, &mut mi).as_bool() {
            let work_w = (mi.rcWork.right - mi.rcWork.left) as f32;
            let work_h = (mi.rcWork.bottom - mi.rcWork.top) as f32;
            let max_sw = ((work_w * 0.94) / AppState::SETTINGS_WIDTH).max(0.82);
            let max_sh = ((work_h * 0.94) / AppState::SETTINGS_HEIGHT).max(0.82);
            return desired_scale.min(max_sw).min(max_sh).max(0.85);
        }
    }
    desired_scale
}

pub fn settings_dims_for_state(state: &AppState) -> (u32, u32, f32) {
    let s = state.type_scale.ui_scale();
    (
        (AppState::SETTINGS_WIDTH * s).round().max(1.0) as u32,
        (AppState::SETTINGS_HEIGHT * s).round().max(1.0) as u32,
        s,
    )
}

unsafe fn ensure_settings_buffers(ui: &mut SettingsUi, w: u32, h: u32, _pane_w: u32, _pane_h: u32) {
    ui.width = w.max(1);
    ui.height = h.max(1);
    if ui.fonts.is_none() {
        ui.fonts = DWriteTextCache::new().ok();
    }
}

unsafe fn create_settings_hwnd(
    win_x: i32,
    win_y: i32,
    w: i32,
    h: i32,
    h_instance: HMODULE,
) -> std::result::Result<(HWND, DCompHost), ()> {
    if let Ok(hwnd) = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOOLWINDOW,
        SETTINGS_CLASS_NAME,
        SETTINGS_WINDOW_NAME,
        WS_POPUP,
        win_x,
        win_y,
        w,
        h,
        None,
        None,
        h_instance,
        None,
    ) {
        if let Ok(host) = DCompHost::new(hwnd, w.max(1) as u32, h.max(1) as u32) {
            return Ok((hwnd, host));
        }
        let _ = DestroyWindow(hwnd);
    }

    Err(())
}

pub fn open_or_focus(state: Arc<Mutex<AppState>>) {
    unsafe {
        let existing = SETTINGS_HWND.load(Ordering::Acquire);
        if existing != 0 {
            let hwnd = HWND(existing as *mut std::ffi::c_void);
            if IsWindow(hwnd).as_bool() {
                set_settings_state(state.clone());
                if let Ok(mut st) = state.lock() {
                    st.settings_open = true;
                    st.windows_transparency_enabled =
                        notifications::is_windows_transparency_enabled();
                    st.windows_animations_enabled =
                        notifications::is_windows_animations_enabled();
                    st.anim_settings_cat_y = AppState::settings_cat_pill_y(st.settings_category);
                    st.anim_settings_cat_vel = 0.0;
                    st.anim_settings_pane_t = 1.0;
                    st.anim_settings_open_t = 0.0;
                    st.sync_switches_immediate();
                }
                redraw_settings_with_cache(hwnd, true);
                let _ = SetWindowPos(
                    hwnd,
                    HWND_TOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
                );
                let _ = SetForegroundWindow(hwnd);
                if let Ok(st) = state.lock() {
                    sync_settings_timer(hwnd, st.needs_settings_timer_ms());
                }
                return;
            }
            SETTINGS_HWND.store(0, Ordering::Release);
        }

        set_settings_state(state.clone());
        let (desired_scale, cat) = if let Ok(mut st) = state.lock() {
            st.windows_transparency_enabled = notifications::is_windows_transparency_enabled();
            st.windows_animations_enabled = notifications::is_windows_animations_enabled();
            st.settings_open = true;
            st.settings_hover_idx = None;
            st.settings_hover_slots = [0.0; 48];
            st.anim_settings_cat_y = AppState::settings_cat_pill_y(st.settings_category);
            st.anim_settings_cat_vel = 0.0;
            st.anim_settings_pane_t = 1.0;
            st.anim_settings_open_t = 0.0;
            st.sync_switches_immediate();
            (st.type_scale.ui_scale(), st.settings_category)
        } else {
            (1.0, SettingsCategory::General)
        };
        let s = effective_settings_scale(HWND::default(), desired_scale);
        let w = (AppState::SETTINGS_WIDTH * s).round().max(1.0) as u32;
        let h = (AppState::SETTINGS_HEIGHT * s).round().max(1.0) as u32;
        let pane_w = ((PANE_W * s).round() + (PANE_BLEED * s).round() * 2.0).max(1.0) as u32;
        let full_pane_h = (pane_content_height(cat) + 10.0).max(PANE_H);
        let pane_h = (full_pane_h * s).round().max(1.0) as u32;
        SETTINGS_UI.with_borrow_mut(|ui| {
            ensure_settings_buffers(ui, w, h, pane_w, pane_h);
        });

        let Ok(h_instance) = GetModuleHandleW(None) else {
            return;
        };

        if !CLASS_REGISTERED.swap(true, Ordering::AcqRel) {
            let app_icon = crate::window::load_app_icon(32);
            let app_icon_sm = crate::window::load_app_icon(16);
            let wnd_class = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(settings_wnd_proc),
                hInstance: h_instance.into(),
                hIcon: app_icon,
                hIconSm: app_icon_sm,
                lpszClassName: SETTINGS_CLASS_NAME,
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                ..Default::default()
            };
            let _ = RegisterClassExW(&wnd_class);
        }

        let screen_w = GetSystemMetrics(SM_CXSCREEN);
        let screen_h = GetSystemMetrics(SM_CYSCREEN);
        let win_x = ((screen_w - w as i32) / 2).max(16);
        let win_y = ((screen_h - h as i32) / 2).max(16);

        if let Ok((hwnd, host)) = create_settings_hwnd(win_x, win_y, w as i32, h as i32, h_instance)
        {
            SETTINGS_UI.with_borrow_mut(|ui| {
                ui.dcomp = Some(host);
            });
            SETTINGS_HWND.store(hwnd.0 as isize, Ordering::Release);
            let force_disable: i32 = 1;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_TRANSITIONS_FORCEDISABLED,
                &force_disable as *const i32 as *const core::ffi::c_void,
                std::mem::size_of::<i32>() as u32,
            );
            crate::borders::set_window_borderless(hwnd);
            redraw_settings(hwnd);
            // Kick off the gear-open choreography timer.
            if let Ok(st) = state.lock() {
                sync_settings_timer(hwnd, st.needs_settings_timer_ms());
            }
            let _ = SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                win_x,
                win_y,
                w as i32,
                h as i32,
                SWP_SHOWWINDOW,
            );
            let _ = SetForegroundWindow(hwnd);
        }
    }
}

unsafe fn tick_settings_animation(hwnd: HWND) {
    let now = std::time::Instant::now();
    let dt = SETTINGS_UI.with_borrow_mut(|ui| {
        let d = if let Some(prev) = ui.last_anim {
            now.duration_since(prev).as_secs_f32().clamp(0.001, 0.033)
        } else {
            0.016
        };
        ui.last_anim = Some(now);
        d
    });

    let mut changed = false;
    let mut desired_ms = None;
    if let Some(state_mutex) = get_settings_state()
        && let Ok(mut st) = state_mutex.lock()
    {
        let prev_t = st.anim_time;
        changed |= st.update_settings_animation(dt);
        if st.show_mascot && st.are_animations_active() && (st.anim_time - prev_t).abs() < 1e-6 {
            st.anim_time += dt;
            changed = true;
        }
        desired_ms = st.needs_settings_timer_ms();
    }
    sync_settings_timer(hwnd, desired_ms);
    if changed {
        redraw_settings_with_cache(hwnd, true);
    }
}

unsafe fn sync_settings_timer(hwnd: HWND, desired_ms: Option<u32>) {
    let target = desired_ms.unwrap_or(0);
    crate::window::set_high_res_slot(2, target != 0 && target <= 30);
    let action = SETTINGS_UI.with_borrow_mut(|ui| {
        if target == ui.timer_ms {
            None
        } else {
            let prev = ui.timer_ms;
            if target == 0 {
                ui.last_anim = None;
            } else if prev == 0 {
                ui.last_anim = Some(std::time::Instant::now());
            }
            ui.timer_ms = target;
            Some(target)
        }
    });
    if let Some(ms) = action {
        if ms == 0 {
            let _ = KillTimer(hwnd, TIMER_SETTINGS_ANIM_ID);
            crate::window::set_settings_pacer(hwnd, 0);
        } else if ms <= 30 {
            let _ = KillTimer(hwnd, TIMER_SETTINGS_ANIM_ID);
            crate::window::set_settings_pacer(hwnd, ms);
        } else {
            crate::window::set_settings_pacer(hwnd, 0);
            SetTimer(hwnd, TIMER_SETTINGS_ANIM_ID, ms, None);
        }
    }
}

#[allow(dead_code)]
unsafe fn redraw_settings(hwnd: HWND) {
    redraw_settings_with_cache(hwnd, false);
}

unsafe fn redraw_settings_with_cache(hwnd: HWND, _allow_pane_cache: bool) {
    let (snapshot, desired_ms) = if let Some(state_mutex) = get_settings_state() {
        if let Ok(st) = state_mutex.lock() {
            (st.clone(), st.needs_settings_timer_ms())
        } else {
            return;
        }
    } else {
        return;
    };

    sync_settings_timer(hwnd, desired_ms);

    let s = effective_settings_scale(hwnd, snapshot.type_scale.ui_scale());
    let int_w = (AppState::SETTINGS_WIDTH * s).round().max(1.0) as i32;
    let int_h = (AppState::SETTINGS_HEIGHT * s).round().max(1.0) as i32;
    let pane_w_px = ((PANE_W * s).round() + (PANE_BLEED * s).round() * 2.0).max(1.0) as u32;
    let full_pane_h = (pane_content_height(snapshot.settings_category) + 10.0).max(PANE_H);
    let pane_h_px = (full_pane_h * s).round().max(1.0) as u32;

    // Preferences always asks for the acrylic backdrop. Transparency is a
    // Windows system preference; the old in-app Frosted toggle was removed.
    let blur_spec = if backdrop::blur_available() {
        backdrop::set_blur_px(CALIBRATED_BLUR_PX);
        let r = 22.0 * s;
        Some(BlurSpec {
            x: 0.0,
            y: 0.0,
            w: int_w as f32,
            h: int_h as f32,
            radii: (r, r, r, r),
            blur_px: CALIBRATED_BLUR_PX,
            box1_h: None,
            extra_boxes: None,
        })
    } else {
        None
    };

    let mut cur_rc = RECT::default();
    if GetWindowRect(hwnd, &mut cur_rc).is_ok() {
        let cur_w = cur_rc.right - cur_rc.left;
        let cur_h = cur_rc.bottom - cur_rc.top;
        if cur_w != int_w || cur_h != int_h {
            let cx = cur_rc.left + cur_w / 2;
            let cy = cur_rc.top + cur_h / 2;
            let mut nx = cx - int_w / 2;
            let mut ny = cy - int_h / 2;
            let mut mi = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            if GetMonitorInfoW(mon, &mut mi).as_bool() {
                nx = nx.clamp(
                    mi.rcWork.left,
                    (mi.rcWork.right - int_w).max(mi.rcWork.left),
                );
                ny = ny.clamp(mi.rcWork.top, (mi.rcWork.bottom - int_h).max(mi.rcWork.top));
            }
            let _ = SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                nx,
                ny,
                int_w,
                int_h,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }

    SETTINGS_UI.with_borrow_mut(|ui| {
        ensure_settings_buffers(ui, int_w as u32, int_h as u32, pane_w_px, pane_h_px);
        let SettingsUi {
            ref mut d2d_cache,
            ref mut fonts,
            ref mut hits,
            ref mut slot_map,
            ref mut last_max_scroll,
            ref mut dcomp,
            pointer,
            ..
        } = *ui;
        let Some(fonts) = fonts.as_mut() else {
            return;
        };
        if dcomp.is_none() {
            *d2d_cache = None;
            *dcomp = DCompHost::new(hwnd, int_w as u32, int_h as u32).ok();
        }
        let mut ok = false;
        let mut blur_failed = false;
        if let Some(host) = dcomp.as_mut() {
            let resize_ok = host.resize(int_w as u32, int_h as u32).is_ok();
            if resize_ok && let Ok(ctx) = host.begin_d2d_draw() {
                if d2d_cache.is_none() {
                    *d2d_cache = D2DResourceCache::new(ctx).ok();
                }
                if let Some(cache) = d2d_cache.as_mut() {
                    let (new_hits, new_slots, max_scroll) = render_settings_d2d(
                        ctx,
                        cache,
                        fonts,
                        int_w as u32,
                        int_h as u32,
                        &snapshot,
                        pointer,
                    );
                    *hits = new_hits;
                    *slot_map = new_slots;
                    *last_max_scroll = max_scroll;
                }
                ok = host.end_d2d_draw_and_present().is_ok();
                if ok {
                    let blur_ok = host.set_blur(blur_spec);
                    if blur_spec.is_some() && !blur_ok {
                        blur_failed = true;
                    }
                }
            }
        }
        if !ok {
            *d2d_cache = None;
            // BH-33: Drop old DCompHost FIRST so DesktopWindowTarget::Close() releases HWND.
            *dcomp = None;
            if let Ok(mut new_host) = DCompHost::new(hwnd, int_w as u32, int_h as u32) {
                if let Ok(ctx) = new_host.begin_d2d_draw() {
                    *d2d_cache = D2DResourceCache::new(ctx).ok();
                    if let Some(cache) = d2d_cache.as_mut() {
                        let (new_hits, new_slots, max_scroll) = render_settings_d2d(
                            ctx,
                            cache,
                            fonts,
                            int_w as u32,
                            int_h as u32,
                            &snapshot,
                            pointer,
                        );
                        *hits = new_hits;
                        *slot_map = new_slots;
                        *last_max_scroll = max_scroll;
                    }
                    if new_host.end_d2d_draw_and_present().is_ok() {
                        let blur_ok = new_host.set_blur(blur_spec);
                        if blur_spec.is_some() && !blur_ok {
                            blur_failed = true;
                        }
                    }
                }
                *dcomp = Some(new_host);
            }
        }
        if blur_failed {
            backdrop::mark_unavailable();
            crate::window::post_redraw();
            post_redraw();
        }
    });
}

unsafe fn refresh_hover_after_redraw(hwnd: HWND) {
    let refreshed_slot = SETTINGS_UI.with_borrow_mut(|ui| {
        let r = ui.pointer.and_then(|(mx, my)| {
            ui.hits.iter().position(|h| {
                mx >= h.rect.x()
                    && mx <= h.rect.x() + h.rect.width()
                    && my >= h.rect.y()
                    && my <= h.rect.y() + h.rect.height()
            })
        });
        let slot = r.and_then(|idx| ui.slot_map.get(idx).copied());
        ui.hover_idx = slot;
        slot
    });
    let mut post_ms = None;
    if let Some(state_mutex) = get_settings_state()
        && let Ok(mut st) = state_mutex.lock()
    {
        st.settings_hover_idx = refreshed_slot;
        if let Some(i) = refreshed_slot
            && st.micro_interactions
            && i < st.settings_hover_slots.len()
        {
            st.settings_hover_slots[i] = st.settings_hover_slots[i].max(0.02);
        }
        post_ms = st.needs_settings_timer_ms();
    }
    sync_settings_timer(hwnd, post_ms);
}

unsafe extern "system" fn settings_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        settings_wnd_proc_inner(hwnd, msg, wparam, lparam)
    })) {
        Ok(res) => res,
        Err(_) => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn hide_settings_window(hwnd: HWND) {
    let _ = ShowWindow(hwnd, SW_HIDE);
    crate::window::clear_settings_pacer_in_flight();
    // BH-04: ReleaseCapture synchronously dispatches WM_CAPTURECHANGED which borrows
    // SETTINGS_UI mutably — release the RefCell borrow BEFORE calling ReleaseCapture.
    let had_capture = SETTINGS_UI.with_borrow_mut(|ui| {
        let had_drag = ui.drag_origin.take().is_some();
        let had_sb = std::mem::replace(&mut ui.dragging_scrollbar, false);
        had_drag || had_sb
    });
    if had_capture {
        let _ = ReleaseCapture();
    }
    let _ = DestroyWindow(hwnd);
}

unsafe fn settings_wnd_proc_inner(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_DPICHANGED => {
            if lparam.0 != 0 {
                let suggested = *(lparam.0 as *const RECT);
                let _ = SetWindowPos(
                    hwnd,
                    HWND(std::ptr::null_mut()),
                    suggested.left,
                    suggested.top,
                    (suggested.right - suggested.left).max(1),
                    (suggested.bottom - suggested.top).max(1),
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            SETTINGS_UI.with_borrow_mut(|ui| {
                let w = ui.width.max(1);
                let h = ui.height.max(1);
                if let Some(ref mut host) = ui.dcomp
                    && host.rebind_for_dpi_change(w, h).is_err()
                {
                    ui.dcomp = None;
                    ui.d2d_cache = None;
                }
            });
            redraw_settings(hwnd);
            LRESULT(0)
        }
        WM_APP_SETTINGS_REDRAW => {
            redraw_settings_with_cache(hwnd, true);
            LRESULT(0)
        }
        WM_APP_SETTINGS_CLOSE | WM_CLOSE => {
            hide_settings_window(hwnd);
            LRESULT(0)
        }
        WM_APP_SETTINGS_HIGHRES_TICK => {
            tick_settings_animation(hwnd);
            crate::window::clear_settings_pacer_in_flight();
            LRESULT(0)
        }
        WM_SETTINGCHANGE => {
            let win_trans = notifications::is_windows_transparency_enabled();
            let win_anim = notifications::is_windows_animations_enabled();
            if let Some(state_mutex) = get_settings_state()
                && let Ok(mut st) = state_mutex.lock()
            {
                st.windows_transparency_enabled = win_trans;
                st.windows_animations_enabled = win_anim;
            }
            redraw_settings(hwnd);
            LRESULT(0)
        }
        WM_NCHITTEST => {
            let (w, h) = SETTINGS_UI.with_borrow(|ui| {
                if ui.width > 0 && ui.height > 0 {
                    (ui.width as i32, ui.height as i32)
                } else {
                    (
                        AppState::SETTINGS_WIDTH as i32,
                        AppState::SETTINGS_HEIGHT as i32,
                    )
                }
            });
            let sx = (lparam.0 & 0xffff) as i16 as i32;
            let sy = ((lparam.0 >> 16) & 0xffff) as i16 as i32;
            let mut pt = POINT { x: sx, y: sy };
            let _ = ScreenToClient(hwnd, &mut pt);
            if pt.x >= 0 && pt.x < w && pt.y >= 0 && pt.y < h {
                return LRESULT(1); // HTCLIENT
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) as u16 as i16) as f32;
            let scroll_delta = (-delta / 120.0) * 96.0;
            let max_scroll = SETTINGS_UI.with_borrow(|ui| ui.last_max_scroll);
            let mut moved = false;
            if let Some(state_mutex) = get_settings_state()
                && let Ok(mut st) = state_mutex.lock()
            {
                let cat = st.settings_category;
                let cur = st.settings_scroll_target(cat);
                let clamped = (cur + scroll_delta).clamp(0.0, max_scroll.max(0.0));
                if (clamped - cur).abs() > 0.1 {
                    st.set_settings_scroll(cat, clamped);
                    moved = true;
                }
            }
            if moved {
                redraw_settings_with_cache(hwnd, true);
                refresh_hover_after_redraw(hwnd);
            }
            LRESULT(0)
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            let vk = wparam.0 as u16;
            let mut recording_handled = false;
            let mut sync_hotkeys = false;
            if let Some(state_mutex) = get_settings_state()
                && let Ok(mut st) = state_mutex.lock()
                && st.hotkey_recording.is_some()
            {
                recording_handled = true;
                if vk == VK_ESCAPE.0 {
                    st.hotkey_recording = None;
                    st.hotkey_error = None;
                } else if !matches!(
                    VIRTUAL_KEY(vk),
                    VK_CONTROL
                        | VK_LCONTROL
                        | VK_RCONTROL
                        | VK_MENU
                        | VK_LMENU
                        | VK_RMENU
                        | VK_SHIFT
                        | VK_LSHIFT
                        | VK_RSHIFT
                        | VK_LWIN
                        | VK_RWIN
                ) {
                    let mut mods = 0u32;
                    if (GetKeyState(VK_CONTROL.0 as i32) & (0x8000u16 as i16)) != 0 {
                        mods |= HotkeyBinding::MOD_CONTROL;
                    }
                    if (GetKeyState(VK_MENU.0 as i32) & (0x8000u16 as i16)) != 0 {
                        mods |= HotkeyBinding::MOD_ALT;
                    }
                    if (GetKeyState(VK_SHIFT.0 as i32) & (0x8000u16 as i16)) != 0 {
                        mods |= HotkeyBinding::MOD_SHIFT;
                    }
                    if ((GetKeyState(VK_LWIN.0 as i32) | GetKeyState(VK_RWIN.0 as i32))
                        & (0x8000u16 as i16))
                        != 0
                    {
                        mods |= HotkeyBinding::MOD_WIN;
                    }
                    if let Ok(true) = st.try_commit_recorded_hotkey(HotkeyBinding::new(mods, vk as u32))
                    {
                        sync_hotkeys = true;
                    }
                }
            }
            if recording_handled {
                if sync_hotkeys {
                    crate::window::request_sync_hotkeys();
                    crate::window::post_redraw();
                }
                redraw_settings(hwnd);
                return LRESULT(0);
            }
            if vk == VK_ESCAPE.0 {
                hide_settings_window(hwnd);
                return LRESULT(0);
            }
            let max_scroll = SETTINGS_UI.with_borrow(|ui| ui.last_max_scroll.max(0.0));
            let mut changed = false;
            if let Some(state_mutex) = get_settings_state()
                && let Ok(mut st) = state_mutex.lock()
            {
                let cat = st.settings_category;
                let cur = st.settings_scroll_target(cat);
                match vk {
                    k if k == VK_DOWN.0 => {
                        let next = (cur + 64.0).clamp(0.0, max_scroll);
                        if (next - cur).abs() > 0.1 {
                            st.set_settings_scroll(cat, next);
                            changed = true;
                        }
                    }
                    k if k == VK_UP.0 => {
                        let next = (cur - 64.0).clamp(0.0, max_scroll);
                        if (next - cur).abs() > 0.1 {
                            st.set_settings_scroll(cat, next);
                            changed = true;
                        }
                    }
                    k if k == VK_NEXT.0 => {
                        let next = (cur + 240.0).clamp(0.0, max_scroll);
                        if (next - cur).abs() > 0.1 {
                            st.set_settings_scroll(cat, next);
                            changed = true;
                        }
                    }
                    k if k == VK_PRIOR.0 => {
                        let next = (cur - 240.0).clamp(0.0, max_scroll);
                        if (next - cur).abs() > 0.1 {
                            st.set_settings_scroll(cat, next);
                            changed = true;
                        }
                    }
                    k if k == VK_HOME.0 => {
                        if cur > 0.1 {
                            st.set_settings_scroll(cat, 0.0);
                            changed = true;
                        }
                    }
                    k if k == VK_END.0 => {
                        if (max_scroll - cur).abs() > 0.1 {
                            st.set_settings_scroll(cat, max_scroll);
                            changed = true;
                        }
                    }
                    k if k == VK_TAB.0 => {
                        let shift = GetKeyState(VK_SHIFT.0 as i32) < 0;
                        let all = SettingsCategory::ALL;
                        let idx = cat.index();
                        let next_cat = if shift {
                            all[(idx + all.len() - 1) % all.len()]
                        } else {
                            all[(idx + 1) % all.len()]
                        };
                        st.set_settings_category(next_cat);
                        changed = true;
                    }
                    0x31..=0x35 => {
                        let idx = (vk - 0x31) as usize;
                        if let Some(&next_cat) = SettingsCategory::ALL.get(idx)
                            && st.settings_category != next_cat
                        {
                            st.set_settings_category(next_cat);
                            changed = true;
                        }
                    }
                    _ => {}
                }
            }
            if changed {
                redraw_settings_with_cache(hwnd, true);
                refresh_hover_after_redraw(hwnd);
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_MOUSEMOVE => {
            let px = (lparam.0 & 0xffff) as i16 as f32;
            let py = ((lparam.0 >> 16) & 0xffff) as i16 as f32;
            let (drag_origin, dragging_sb, ui_h, max_scroll) =
                SETTINGS_UI.with_borrow_mut(|ui| {
                    ui.pointer = Some((px, py));
                    (
                        ui.drag_origin,
                        ui.dragging_scrollbar,
                        ui.height,
                        ui.last_max_scroll,
                    )
                });

            if dragging_sb && max_scroll > 0.5 {
                let s = if ui_h > 0 {
                    (ui_h as f32 / AppState::SETTINGS_HEIGHT).max(0.5)
                } else {
                    1.0
                };
                let track_y = (PANE_Y + 6.0) * s;
                let track_h = ((PANE_H - 12.0) * s).max(1.0);
                let frac = ((py - track_y) / track_h).clamp(0.0, 1.0);
                let mut moved = false;
                if let Some(state_mutex) = get_settings_state()
                    && let Ok(mut st) = state_mutex.lock()
                {
                    let cat = st.settings_category;
                    let target = frac * max_scroll;
                    if (st.settings_scroll(cat) - target).abs() > 0.25 {
                        st.set_settings_scroll_immediate(cat, target);
                        moved = true;
                    }
                }
                if moved {
                    redraw_settings_with_cache(hwnd, true);
                }
                return LRESULT(0);
            }

            if let Some((start_cur, start_win)) = drag_origin {
                let mut cur = POINT::default();
                if GetCursorPos(&mut cur).is_ok() {
                    let nx = start_win.x + (cur.x - start_cur.x);
                    let ny = start_win.y + (cur.y - start_cur.y);
                    let _ = SetWindowPos(
                        hwnd,
                        HWND_TOPMOST,
                        nx,
                        ny,
                        0,
                        0,
                        SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
                return LRESULT(0);
            }

            let need_track = SETTINGS_UI.with_borrow_mut(|ui| {
                if !ui.tracking_mouse {
                    ui.tracking_mouse = true;
                    true
                } else {
                    false
                }
            });
            if need_track {
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                let _ = TrackMouseEvent(&mut tme);
            }

            let (new_slot, idx_changed) = SETTINGS_UI.with_borrow_mut(|ui| {
                let raw_pos = ui.hits.iter().position(|h| {
                    px >= h.rect.x()
                        && px <= h.rect.x() + h.rect.width()
                        && py >= h.rect.y()
                        && py <= h.rect.y() + h.rect.height()
                });
                let slot = raw_pos.and_then(|idx| ui.slot_map.get(idx).copied());
                let changed = slot != ui.hover_idx;
                if changed {
                    ui.hover_idx = slot;
                }
                (slot, changed)
            });

            if idx_changed {
                if let Some(state_mutex) = get_settings_state()
                    && let Ok(mut st) = state_mutex.lock()
                {
                    st.settings_hover_idx = new_slot;
                    if let Some(i) = new_slot
                        && st.micro_interactions
                        && i < st.settings_hover_slots.len()
                    {
                        st.settings_hover_slots[i] = st.settings_hover_slots[i].max(0.02);
                    }
                }
                redraw_settings_with_cache(hwnd, true);
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE_CODE => {
            SETTINGS_UI.with_borrow_mut(|ui| {
                ui.tracking_mouse = false;
                ui.pointer = None;
                ui.hover_idx = None;
            });
            if let Some(state_mutex) = get_settings_state()
                && let Ok(mut st) = state_mutex.lock()
            {
                st.settings_hover_idx = None;
            }
            redraw_settings_with_cache(hwnd, true);
            LRESULT(0)
        }
        WM_CAPTURECHANGED => {
            SETTINGS_UI.with_borrow_mut(|ui| {
                ui.drag_origin = None;
                ui.dragging_scrollbar = false;
            });
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let (was_dragging, was_sb) = SETTINGS_UI.with_borrow_mut(|ui| {
                let sb = ui.dragging_scrollbar;
                ui.dragging_scrollbar = false;
                (ui.drag_origin.take().is_some(), sb)
            });
            if was_dragging || was_sb {
                let _ = ReleaseCapture();
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let px = (lparam.0 & 0xffff) as i16 as f32;
            let py = ((lparam.0 >> 16) & 0xffff) as i16 as f32;

            // Check right scrollbar click / drag first
            let (sb_hit, max_scroll, ui_h) = SETTINGS_UI.with_borrow(|ui| {
                let s = if ui.width > 0 {
                    (ui.width as f32 / AppState::SETTINGS_WIDTH).max(0.5)
                } else {
                    1.0
                };
                let sb_x0 = (PANE_X + PANE_W) * s;
                let sb_y0 = PANE_Y * s;
                let sb_y1 = (PANE_Y + PANE_H) * s;
                let hit = ui.last_max_scroll > 0.5 && px >= sb_x0 && py >= sb_y0 && py <= sb_y1;
                (hit, ui.last_max_scroll, ui.height)
            });
            if sb_hit {
                SETTINGS_UI.with_borrow_mut(|ui| {
                    ui.dragging_scrollbar = true;
                });
                SetCapture(hwnd);
                let s = if ui_h > 0 {
                    (ui_h as f32 / AppState::SETTINGS_HEIGHT).max(0.5)
                } else {
                    1.0
                };
                let track_y = (PANE_Y + 6.0) * s;
                let track_h = ((PANE_H - 12.0) * s).max(1.0);
                let frac = ((py - track_y) / track_h).clamp(0.0, 1.0);
                if let Some(state_mutex) = get_settings_state()
                    && let Ok(mut st) = state_mutex.lock()
                {
                    let cat = st.settings_category;
                    st.set_settings_scroll_immediate(cat, frac * max_scroll);
                }
                redraw_settings_with_cache(hwnd, true);
                return LRESULT(0);
            }

            let hit_action = SETTINGS_UI.with_borrow(|ui| {
                ui.hits
                    .iter()
                    .find(|h| {
                        px >= h.rect.x()
                            && px <= h.rect.x() + h.rect.width()
                            && py >= h.rect.y()
                            && py <= h.rect.y() + h.rect.height()
                    })
                    .map(|h| h.action)
            });

            if let Some(act) = hit_action {
                let mut effects = None;
                if let Some(state_mutex) = get_settings_state()
                    && let Ok(mut st) = state_mutex.lock()
                {
                    effects = st.apply_setting_action(act);
                }
                let active_hwnd = hwnd;
                if let Some(eff) = effects {
                    if let Some(enabled) = eff.update_autostart {
                        crate::autostart::set_autostart(enabled);
                    }
                    if eff.trigger_purge {
                        crate::window::request_purge();
                    }
                    if eff.open_win_notif_settings {
                        let needs_privacy = get_settings_state()
                            .and_then(|arc| {
                                arc.lock().ok().map(|st| {
                                    !matches!(
                                        st.notif_listener_status.as_str(),
                                        "Connected" | "Listening" | "Off"
                                    )
                                })
                            })
                            .unwrap_or(false);
                        if needs_privacy {
                            notifications::open_windows_notification_privacy_settings();
                        } else {
                            notifications::open_windows_notification_settings();
                        }
                        crate::window::NOTIF_SYNC_REQUESTED.store(true, Ordering::Release);
                    }
                    if eff.open_win_personalize_colors {
                        notifications::open_windows_personalize_colors();
                    }
                    if eff.request_notif_access {
                        crate::window::NOTIF_SYNC_REQUESTED.store(true, Ordering::Release);
                    }
                    if let Some(sound) = eff.play_sound {
                        crate::sound::play_sound(sound);
                    }
                    if let Some(mute_win_sound) = eff.sync_win_notif_sound_mute {
                        notifications::sync_windows_notification_sound_mute(mute_win_sound);
                    }
                    if let Some(exclusive) = eff.sync_exclusive_banners
                        && let Some(st_arc) = get_settings_state()
                    {
                        notifications::enqueue_exclusive_windows_banners(
                            exclusive,
                            Box::new(move |suppressed_count| {
                                if let Ok(mut st) = st_arc.lock() {
                                    st.notif_suppressed_apps = suppressed_count;
                                }
                                post_redraw();
                                crate::window::post_redraw();
                            }),
                        );
                    }
                    if let Some(rm_borders) = eff.sync_windows_borders {
                        crate::borders::set_enabled(rm_borders);
                    }
                    if eff.sync_frosted_window
                        && let Some(st_arc) = get_settings_state()
                        && let Ok(mut st) = st_arc.lock()
                    {
                        st.windows_transparency_enabled =
                            notifications::is_windows_transparency_enabled();
                    }
                    if eff.sync_hotkeys {
                        crate::window::request_sync_hotkeys();
                    }
                    if eff.redraw_notch {
                        crate::window::post_redraw();
                    }
                    if eff.quit_app {
                        let _ = DestroyWindow(active_hwnd);
                        crate::window::request_quit();
                        return LRESULT(0);
                    }
                    if eff.close_settings {
                        hide_settings_window(active_hwnd);
                        return LRESULT(0);
                    }
                }
                redraw_settings(active_hwnd);
                refresh_hover_after_redraw(active_hwnd);
            } else {
                let (drag_h, drag_sidebar_x) = SETTINGS_UI.with_borrow(|ui| {
                    let s = if ui.width > 0 {
                        ui.width as f32 / AppState::SETTINGS_WIDTH
                    } else {
                        1.0
                    };
                    (74.0 * s, PANE_X * s)
                });
                if py < drag_h || px < drag_sidebar_x {
                    let mut cur = POINT::default();
                    let mut rc = RECT::default();
                    if GetCursorPos(&mut cur).is_ok() && GetWindowRect(hwnd, &mut rc).is_ok() {
                        SETTINGS_UI.with_borrow_mut(|ui| {
                            ui.drag_origin = Some((
                                cur,
                                POINT {
                                    x: rc.left,
                                    y: rc.top,
                                },
                            ));
                        });
                        SetCapture(hwnd);
                    }
                }
            }
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == TIMER_SETTINGS_ANIM_ID {
                tick_settings_animation(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            SETTINGS_HWND.store(0, Ordering::Release);
            let _ = KillTimer(hwnd, TIMER_SETTINGS_ANIM_ID);
            crate::window::set_settings_pacer(hwnd, 0);
            crate::window::clear_settings_pacer_in_flight();
            crate::window::set_high_res_slot(2, false);
            SETTINGS_UI.with_borrow_mut(|ui| {
                *ui = SettingsUi::default();
            });
            if let Some(state_mutex) = get_settings_state()
                && let Ok(mut st) = state_mutex.lock()
            {
                st.settings_open = false;
                st.settings_hover_idx = None;
                st.settings_hover_slots = [0.0; 48];
            }
            crate::window::post_redraw();
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

const PAD: f32 = 24.0;
const CARD_GAP: f32 = 20.0;
const SEG_PITCH: f32 = 42.0;
const TOGGLE_PITCH: f32 = 48.0;
const CTRL_X_OFF: f32 = 196.0;

/// Unified **Blur-Fade Rise** staggered card offset for Settings category switch (`~45ms` stagger, `+12px -> 0`).
fn card_stagger_offset(pane_t: f32, _dir: f32, card_idx: usize) -> f32 {
    if pane_t >= 0.999 || card_idx == 0 {
        return 0.0;
    }
    let delay = (card_idx as f32 * 0.095).min(0.38);
    let local_t = ((pane_t - delay) / (1.0 - delay)).clamp(0.0, 1.0);
    let e = 1.0 - (1.0 - local_t).powi(4);
    (1.0 - e) * 12.0
}

fn pane_content_height(cat: SettingsCategory) -> f32 {
    match cat {
        SettingsCategory::General => 222.0 + CARD_GAP + 436.0 + CARD_GAP + 196.0,
        SettingsCategory::Motion => 208.0 + CARD_GAP + 172.0,
        SettingsCategory::Notifications => 208.0 + CARD_GAP + 236.0 + CARD_GAP + 134.0,
        SettingsCategory::System => 268.0 + CARD_GAP + 162.0 + CARD_GAP + 172.0,
    }
}

pub fn render_settings_d2d(
    ctx: &windows::Win32::Graphics::Direct2D::ID2D1DeviceContext,
    cache: &mut D2DResourceCache,
    fonts: &mut DWriteTextCache,
    width: u32,
    height: u32,
    state: &AppState,
    pointer: Option<(f32, f32)>,
) -> (Vec<Hit>, Vec<usize>, f32) {
    unsafe {
        ctx.Clear(Some(&windows::Win32::Graphics::Direct2D::Common::D2D1_COLOR_F {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 0.0,
        }));
    }
    let s = (width as f32 / AppState::SETTINGS_WIDTH)
        .min(height as f32 / AppState::SETTINGS_HEIGHT)
        .max(0.5);
    let w = AppState::SETTINGS_WIDTH;
    let h = AppState::SETTINGS_HEIGHT;
    let r = 22.0;
    let frosted = state.is_frosted_active();
    // Gear-open choreography: 0 -> 1 over 420ms (fade + 0.96 -> 1.0 rise).
    let open_t = if state.are_animations_active() {
        state.anim_settings_open_t.clamp(0.0, 1.0)
    } else {
        1.0
    };
    let open_ease = 1.0 - (1.0 - open_t).powi(3);
    let open_alpha = open_ease;
    let open_slide_px = (1.0 - open_ease) * 8.0 * s;

    let pane_top_pad = 4.0;
    let pane_bot_pad = 6.0;
    let content_h = pane_content_height(state.settings_category);
    let max_scroll = (content_h + pane_top_pad + pane_bot_pad - PANE_H).max(0.0);
    let scroll_y = state
        .settings_scroll(state.settings_category)
        .clamp(0.0, max_scroll);

    let mut hits = Vec::new();
    let mut slot_map = Vec::new();

    {
        let mut p = PainterD2D::new(
            ctx,
            cache,
            fonts,
            s,
            0.0,
            open_slide_px,
            pointer,
            &mut hits,
            true,
            open_alpha,
            state.settings_hover_slots,
            state.micro_interactions,
            frosted,
            state.frosted_alpha_pct(),
            state.type_scale,
        );

        let sb_x = 24.0;
        let sb_y = 80.0;
        let sb_w = 196.0;
        let sb_h = 656.0;

        // 1. Borderless Graphite Obsidian Outer Shell (flat macOS-style surface, no aurora bloom
        // and zero per-frame offscreen PushLayer overhead).
        {
            p.rrect_vertical_gradient(0.0, 0.0, w, h, r, cyno_tk::shell_top(), cyno_tk::shell_bot());
            p.text(
                "CyNotch Preferences",
                62.0,
                28.0,
                15.2,
                Weight::Bold,
                cyno_tk::title(),
            );
            p.text(
                "Mahamatra Command Center - v1.0.0",
                62.0,
                45.5,
                10.2,
                Weight::Regular,
                cyno_tk::subtitle(),
            );
            p.rrect(20.0, 64.0, w - 40.0, 1.0, 0.0, rgba(255, 255, 255, 18));

            // macOS-style flat sidebar: no nested card, just a quiet divider.
            p.rrect(
                sb_x + sb_w + 4.0,
                sb_y + 8.0,
                1.0,
                sb_h - 16.0,
                0.0,
                rgba(255, 255, 255, 16),
            );

            let foot_y = sb_y + sb_h - 122.0;
            p.rrect(
                sb_x + 14.0,
                foot_y - 14.0,
                sb_w - 28.0,
                1.0,
                0.0,
                rgba(255, 255, 255, 18),
            );
            p.text(
                "Keyboard Shortcuts",
                sb_x + 22.0,
                foot_y + 23.0,
                10.5,
                Weight::Bold,
                cyno_tk::accent_mist(),
            );
            p.text(
                "Ctrl+Alt+C  -  Toggle",
                sb_x + 22.0,
                foot_y + 46.0,
                9.8,
                Weight::Regular,
                cyno_tk::subtitle(),
            );
            p.text(
                "Ctrl+Alt+M  -  Purge",
                sb_x + 22.0,
                foot_y + 66.0,
                9.8,
                Weight::Regular,
                cyno_tk::subtitle(),
            );
            p.text(
                "Ctrl+Alt+S  -  Capture",
                sb_x + 22.0,
                foot_y + 86.0,
                9.8,
                Weight::Regular,
                cyno_tk::subtitle(),
            );

            // Sidebar Pills with Framer-Motion spring-gliding active indicator
            let pill_x = sb_x + 12.0;
            let pill_w = sb_w - 24.0;
            let pill_h = 44.0;
            let active_pill_y = if state.are_animations_active() {
                state.anim_settings_cat_y
            } else {
                AppState::settings_cat_pill_y(state.settings_category)
            };
            p.luminous_pill_button_t(
                pill_x,
                active_pill_y,
                pill_w,
                pill_h,
                11.0,
                cyno_tk::accent_deep(),
                cyno_tk::accent(),
                cyno_tk::accent_hi(),
                0.0,
            );
            for (idx, cat) in SettingsCategory::ALL.into_iter().enumerate() {
                let iy = AppState::settings_cat_pill_y(cat);
                let slot_idx = 1 + idx;
                let ht = if state.micro_interactions {
                    if slot_idx < state.settings_hover_slots.len() {
                        state.settings_hover_slots[slot_idx]
                    } else {
                        0.0
                    }
                } else if p.hot(pill_x, iy, pill_w, pill_h) {
                    1.0
                } else {
                    0.0
                };
                let under_pill = (1.0 - ((active_pill_y - iy).abs() / 52.0)).clamp(0.0, 1.0);
                if under_pill < 0.5 && ht > 0.02 {
                    p.rrect(
                        pill_x,
                        iy - 0.35 * ht,
                        pill_w,
                        pill_h,
                        11.0,
                        fade(rgba(255, 255, 255, 20), ht),
                    );
                }
                let ic = match cat {
                    SettingsCategory::General => Icon::Display,
                    SettingsCategory::Motion => Icon::Activity,
                    SettingsCategory::Notifications => Icon::Bell,
                    SettingsCategory::System => Icon::Settings,
                };
                let rest_col = lerp_color(cyno_tk::subtitle(), cyno_tk::title(), ht);
                let col = lerp_color(rest_col, cyno_tk::title(), under_pill);
                icons::draw(&mut p, ic, pill_x + 12.0, iy + 15.0, 14.0, col);
                p.text(
                    cat.label(),
                    pill_x + 34.0,
                    iy + 26.5,
                    11.8,
                    if under_pill > 0.5 {
                        Weight::Bold
                    } else {
                        Weight::Semibold
                    },
                    col,
                );
            }
        }

        // 2. Draggable Top Header Dynamic Controls (Mascot, Close Button)
        let anim_t = state.anim_time;
        Renderer::draw_cyno_mascot(&mut p, 36.0, 32.0, 1.04, state.mascot_mood(), anim_t, false);

        let close_x = w - 48.0;
        let close_y = 17.0;
        let close_sz = 28.0;

        let close_ht = p.hot_t(close_x, close_y, close_sz, close_sz);
        p.tactile_surface_pill_t(close_x, close_y, close_sz, close_sz, 14.0, close_ht, None);
        if close_ht > 0.02 {
            p.rrect(
                close_x,
                close_y - 0.55 * close_ht,
                close_sz,
                close_sz,
                14.0,
                fade(rgba(220, 38, 38, 195), close_ht),
            );
        }
        icons::draw(
            &mut p,
            Icon::Close,
            close_x + 8.0,
            close_y + 8.0 - 0.55 * close_ht,
            12.0,
            lerp_color(cyno_tk::subtitle(), cyno_tk::title(), close_ht),
        );
        p.hit(close_x, close_y, close_sz, close_sz, Action::CloseSettings);

        // 3. Register Sidebar Category Hit Targets (visuals cached in SETTINGS_CHROME)
        let pill_x = sb_x + 12.0;
        let pill_w = sb_w - 24.0;
        let pill_h = 44.0;
        for cat in SettingsCategory::ALL {
            let iy = AppState::settings_cat_pill_y(cat);
            p.hit(pill_x, iy, pill_w, pill_h, Action::SetSettingsCategory(cat));
        }
    }

    for i in 0..hits.len() {
        slot_map.push(i);
    }

    // 4. Right Viewport-Clipped Detail Pane (Direct2D native clip + scroll offset)
    let base_slots = hits.len();
    let mut pane_hover_slots = [0.0f32; 48];
    for (i, dst) in pane_hover_slots.iter_mut().enumerate() {
        if base_slots + i < state.settings_hover_slots.len() {
            *dst = state.settings_hover_slots[base_slots + i];
        }
    }
    let pane_x_px = (PANE_X * s).round();
    let pane_y_px = (PANE_Y * s).round();
    let pane_w_px = (PANE_W * s).round();
    let pane_h_px = (PANE_H * s).round();
    let scroll_px = (scroll_y * s).round();

    let mut pane_hits = Vec::new();
    let pane_anim_e = if state.are_animations_active() {
        let u = state.anim_settings_pane_t.clamp(0.0, 1.0);
        1.0 - (1.0 - u).powi(4)
    } else {
        1.0
    };
    let pane_slide_px = if pane_anim_e < 0.999 {
        (1.0 - pane_anim_e) * 12.0 * s
    } else {
        0.0
    };
    let pane_alpha = pane_anim_e.clamp(0.0, 1.0) * open_alpha;
    {
        let mut pp = PainterD2D::new(
            ctx,
            cache,
            fonts,
            s,
            pane_x_px,
            pane_y_px + pane_top_pad * s - scroll_px + pane_slide_px + open_slide_px,
            pointer,
            &mut pane_hits,
            true,
            pane_alpha,
            pane_hover_slots,
            state.micro_interactions,
            frosted,
            state.frosted_alpha_pct(),
            state.type_scale,
        );
        unsafe {
            ctx.PushAxisAlignedClip(
                &windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F {
                    left: pane_x_px - 8.0 * s,
                    top: pane_y_px,
                    right: pane_x_px + pane_w_px + 8.0 * s,
                    bottom: pane_y_px + pane_h_px,
                },
                windows::Win32::Graphics::Direct2D::D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
            );
        }
        let pane_t = if state.are_animations_active() {
            state.anim_settings_pane_t
        } else {
            1.0
        };
        let pane_dir = state.anim_settings_pane_dir;
        match state.settings_category {
            SettingsCategory::General => {
                draw_general_pane(&mut pp, state, 0.0, 0.0, PANE_W, pane_t, pane_dir)
            }
            SettingsCategory::Motion => {
                draw_motion_pane(&mut pp, state, 0.0, 0.0, PANE_W, pane_t, pane_dir)
            }
            SettingsCategory::Notifications => {
                draw_notifications_pane(&mut pp, state, 0.0, 0.0, PANE_W, pane_t, pane_dir)
            }
            SettingsCategory::System => {
                draw_system_pane(&mut pp, state, 0.0, 0.0, PANE_W, pane_t, pane_dir)
            }
        }
        unsafe {
            ctx.PopAxisAlignedClip();
        }
    }

    for (raw_idx, h_item) in pane_hits.into_iter().enumerate() {
        let y0 = h_item.rect.y().max(pane_y_px);
        let y1 = (h_item.rect.y() + h_item.rect.height()).min(pane_y_px + pane_h_px);
        if y1 - y0 >= 8.0 * s
            && let Some(rect) = Rect::from_xywh(h_item.rect.x(), y0, h_item.rect.width(), y1 - y0)
        {
            hits.push(Hit {
                rect,
                action: h_item.action,
            });
            slot_map.push(base_slots + raw_idx);
        }
    }

    // 5. Crisp Scrollbar Pill when pane scrolls
    if max_scroll > 0.5 {
        let mut sb_hits = Vec::new();
        let mut sp = PainterD2D::new(
            ctx,
            cache,
            fonts,
            s,
            0.0,
            0.0,
            None,
            &mut sb_hits,
            false,
            open_alpha,
            [0.0; 48],
            false,
            frosted,
            state.frosted_alpha_pct(),
            state.type_scale,
        );
        let track_x = PANE_X + PANE_W + 7.0;
        let track_y = PANE_Y + 6.0;
        let track_h = PANE_H - 12.0;
        sp.rrect(track_x, track_y, 4.0, track_h, 2.0, rgba(255, 255, 255, 16));
        let total_span = content_h + pane_top_pad + pane_bot_pad;
        let thumb_h = ((PANE_H / total_span) * track_h).clamp(44.0, track_h);
        let thumb_y = track_y + (scroll_y / max_scroll) * (track_h - thumb_h);
        sp.rrect(
            track_x,
            thumb_y,
            4.0,
            thumb_h,
            2.0,
            rgba(196, 146, 255, 150),
        );
    }

    (hits, slot_map, max_scroll)
}

fn switch_val(state: &AppState, id: ToggleId) -> f32 {
    if state.micro_interactions {
        state.switch_t[id as usize]
    } else if state.toggle_target(id) {
        1.0
    } else {
        0.0
    }
}

/// Linear-style row affordances shared by settings controls: a quiet leading
/// glyph and a always-visible status badge. Both are derived from the row's own
/// label/state, so no call site needs to pass extra data.
fn row_icon(label: &str) -> Icon {
    let l = label.to_ascii_lowercase();
    if l.contains("style") || l.contains("shape") { Icon::Display }
    else if l.contains("edge") || l.contains("dock") { Icon::Grip }
    else if l.contains("size") || l.contains("scale") { Icon::Droplet }
    else if l.contains("lock") || l.contains("pin") { Icon::Lock }
    else if l.contains("sound") || l.contains("audio") || l.contains("volume") { Icon::Volume }
    else if l.contains("music") { Icon::Music }
    else if l.contains("notif") || l.contains("alert") { Icon::Bell }
    else if l.contains("speed") || l.contains("motion") || l.contains("anim") { Icon::Activity }
    else if l.contains("memory") || l.contains("ram") || l.contains("purge") { Icon::Zap }
    else if l.contains("full") || l.contains("screen") { Icon::Video }
    else if l.contains("time") || l.contains("clock") || l.contains("dwell") { Icon::Timer }
    else { Icon::Settings }
}

fn draw_segmented_row<T: Copy + PartialEq>(
    p: &mut PainterD2D,
    label: &str,
    row_x: f32,
    row_y: f32,
    ctrl_x: f32,
    ctrl_w: f32,
    current: T,
    items: &[(&str, T, Action)],
) {
    // Linear-style leading glyph: quiet at rest, lifts on hover.
    let row_ht = p.hot_t(row_x - 4.0, row_y, ctrl_w + (ctrl_x - row_x) + 8.0, 36.0);
    let ic_col = lerp_color(cyno_tk::subtitle(), cyno_tk::accent_hi(), row_ht);
    icons::draw(p, row_icon(label), row_x - 2.0, row_y + 7.0, 14.0, ic_col);
    p.text(
        label,
        row_x + 20.0,
        row_y + 18.5,
        11.5,
        Weight::Semibold,
        cyno_tk::title(),
    );
    // The active segment is already violet-filled, so it is self-evident.
    // A separate badge here used to overlap the first chip; removed for a calm,
    // centered segmented row.
    let gap = 7.0;
    let btn_w =
        (ctrl_w - gap * (items.len().saturating_sub(1) as f32)) / (items.len().max(1) as f32);
    let btn_h = 28.0;
    let font_sz = if items.len() >= 6 { 9.8 } else { 10.4 };
    for (i, &(txt, val, act)) in items.iter().enumerate() {
        let bx = ctrl_x + (i as f32) * (btn_w + gap);
        let active = current == val;
        let ht = p.hot_t(bx, row_y, btn_w, btn_h);
        if active {
            p.luminous_pill_button_t(
                bx,
                row_y,
                btn_w,
                btn_h,
                8.5,
                cyno_tk::accent_deep(),
                cyno_tk::accent(),
                cyno_tk::accent_hi(),
                ht,
            );
            p.text_center_shadow_fit(
                txt,
                bx + btn_w / 2.0,
                row_y + 18.0 - 0.7 * ht,
                font_sz,
                Weight::Bold,
                cyno_tk::title(),
                btn_w - 8.0,
            );
        } else {
            p.tactile_surface_pill_t(bx, row_y, btn_w, btn_h, 8.5, ht, None);
            p.text_center_fit(
                txt,
                bx + btn_w / 2.0,
                row_y + 18.0 - 0.55 * ht,
                font_sz,
                Weight::Semibold,
                lerp_color(tok::text_soft(), cyno_tk::title(), ht),
                btn_w - 8.0,
            );
        }
        p.hit(bx, row_y, btn_w, btn_h, act);
    }
}

fn draw_toggle_row(
    p: &mut PainterD2D,
    state: &AppState,
    x: f32,
    y: f32,
    w: f32,
    title: &str,
    sub: &str,
    id: ToggleId,
    action: Action,
) {
    let ht = p.hot_t(x - 6.0, y, w + 12.0, 40.0);
    let dy = -0.8 * ht;
    if ht > 0.02 {
        p.rrect(
            x - 8.0,
            y + 1.0 + dy,
            w + 16.0,
            38.0,
            9.0,
            fade(rgba(255, 255, 255, 15), ht),
        );
    }
    // 2026 Linear/macOS 1px inset hairline separator below row
    p.rrect(x, y + 43.5, w, 1.0, 0.0, rgba(255, 255, 255, 12));
    // Leading glyph + status badge: the row's state is readable at a glance.
    let ic_col = lerp_color(cyno_tk::subtitle(), cyno_tk::accent_hi(), ht);
    icons::draw(p, row_icon(title), x + 2.0, y + 10.0, 14.0, ic_col);
    // No On/Off text badge: the switch's knob position and fill already state
    // the value, and a separate pill used to read as misaligned clutter.
    let tx = x + 24.0;
    let max_text_w = (w - 94.0).max(80.0);
    let t_ell = p.ellipsize(title, 12.0, Weight::Semibold, max_text_w);
    let s_ell = p.ellipsize(sub, 9.8, Weight::Regular, max_text_w);
    p.text(&t_ell, tx, y + 14.5 + dy, 12.0, Weight::Semibold, cyno_tk::title());
    p.text(
        &s_ell,
        tx,
        y + 32.0 + dy,
        9.8,
        Weight::Regular,
        lerp_color(cyno_tk::subtitle(), tok::text_soft(), ht * 0.5),
    );
    let sw_w = 46.0;
    let sw_h = 22.0;
    let sw_x = x + w - sw_w;
    let sw_y = y + 8.0 + dy * 0.5;
    let st = switch_val(state, id);
    p.draw_toggle_switch(sw_x, sw_y, sw_w, sw_h, st, ht);
    p.hit(x - 6.0, y, w + 12.0, 40.0, action);
}

fn draw_general_pane(
    p: &mut PainterD2D,
    state: &AppState,
    px: f32,
    py: f32,
    pw: f32,
    pane_t: f32,
    pane_dir: f32,
) {
    let ix = px + PAD;
    let inner_w = pw - PAD * 2.0;
    let ctrl_x = px + CTRL_X_OFF;
    let ctrl_w = pw - CTRL_X_OFF - PAD;

    // Card 1: Notch Shell & Placement (h = 262)
    let c1_h = 222.0;
    let c1_pitch = 40.0;
    apple_section_card(p, 
        px,
        py,
        pw,
        c1_h,
        16.0,
    );
    p.text(
        "Notch Shell & Placement",
        ix,
        py + 25.0,
        13.5,
        Weight::Bold,
        cyno_tk::title(),
    );
    p.text(
        "Shape, edge dock & size presets",
        ix,
        py + 41.0,
        10.0,
        Weight::Regular,
        cyno_tk::subtitle(),
    );

    draw_segmented_row(
        p,
        "Shell Style",
        ix,
        py + 56.0,
        ctrl_x,
        ctrl_w,
        state.notch_style,
        &[
            (
                "Floating",
                NotchStyle::Floating,
                Action::SetNotchStyle(NotchStyle::Floating),
            ),
            (
                "Edge Flush",
                NotchStyle::EdgeFlush,
                Action::SetNotchStyle(NotchStyle::EdgeFlush),
            ),
        ],
    );
    draw_segmented_row(
        p,
        "Dock Edge",
        ix,
        py + 56.0 + c1_pitch,
        ctrl_x,
        ctrl_w,
        state.placement,
        &[(
            "Top",
            NotchPlacement::Top,
            Action::SetPlacement(NotchPlacement::Top),
        )],
    );
    draw_segmented_row(
        p,
        "Idle Size",
        ix,
        py + 56.0 + c1_pitch * 2.0,
        ctrl_x,
        ctrl_w,
        state.size_preset,
        &[
            (
                "Compact",
                NotchSizePreset::Compact,
                Action::SetSizePreset(NotchSizePreset::Compact),
            ),
            (
                "Standard",
                NotchSizePreset::Standard,
                Action::SetSizePreset(NotchSizePreset::Standard),
            ),
            (
                "Wide",
                NotchSizePreset::Wide,
                Action::SetSizePreset(NotchSizePreset::Wide),
            ),
        ],
    );
    draw_segmented_row(
        p,
        "Hover Size",
        ix,
        py + 56.0 + c1_pitch * 3.0,
        ctrl_x,
        ctrl_w,
        state.expanded_size,
        &[
            (
                "Compact",
                ExpandedSizePreset::Compact,
                Action::SetExpandedSize(ExpandedSizePreset::Compact),
            ),
            (
                "Standard",
                ExpandedSizePreset::Standard,
                Action::SetExpandedSize(ExpandedSizePreset::Standard),
            ),
            (
                "Large",
                ExpandedSizePreset::Large,
                Action::SetExpandedSize(ExpandedSizePreset::Large),
            ),
        ],
    );

    // Position & Lock controls removed from Preferences. Locking stays on the
    // notch itself via the padlock icon; centering is handled by dragging.

    // Card 2: Interaction, Type Scale & Idle Visuals (h = 484; fixed calibrated 15px glass, zero sliders)
    let c2_y = py + c1_h + CARD_GAP + card_stagger_offset(pane_t, pane_dir, 1);
    let c2_h = 436.0;
    apple_section_card(p, 
        px,
        c2_y,
        pw,
        c2_h,
        16.0,
    );
    p.text(
        "Interaction & Idle Visuals",
        ix,
        c2_y + 25.0,
        13.5,
        Weight::Bold,
        cyno_tk::title(),
    );
    p.text(
        "Font size, idle readout, slim bar & live progress ring",
        ix,
        c2_y + 41.0,
        10.0,
        Weight::Regular,
        cyno_tk::subtitle(),
    );

    draw_segmented_row(
        p,
        "Idle Metric",
        ix,
        c2_y + 56.0,
        ctrl_x,
        ctrl_w,
        state.idle_metric,
        &[
            (
                "RAM",
                IdleMetric::Ram,
                Action::SetIdleMetric(IdleMetric::Ram),
            ),
            (
                "Net",
                IdleMetric::NetSpeed,
                Action::SetIdleMetric(IdleMetric::NetSpeed),
            ),
            (
                "CPU",
                IdleMetric::Cpu,
                Action::SetIdleMetric(IdleMetric::Cpu),
            ),
            (
                "Clock",
                IdleMetric::Clock,
                Action::SetIdleMetric(IdleMetric::Clock),
            ),
            (
                "Minimal",
                IdleMetric::Minimal,
                Action::SetIdleMetric(IdleMetric::Minimal),
            ),
        ],
    );
    draw_segmented_row(
        p,
        "Type Scale",
        ix,
        c2_y + 56.0 + c1_pitch,
        ctrl_x,
        ctrl_w,
        state.type_scale,
        &[
            (
                "Compact",
                TypeScale::Compact,
                Action::SetTypeScale(TypeScale::Compact),
            ),
            (
                "Desktop",
                TypeScale::Standard,
                Action::SetTypeScale(TypeScale::Standard),
            ),
            (
                "Large",
                TypeScale::Large,
                Action::SetTypeScale(TypeScale::Large),
            ),
            (
                "X-Large",
                TypeScale::ExtraLarge,
                Action::SetTypeScale(TypeScale::ExtraLarge),
            ),
        ],
    );

    let t_base = c2_y + 98.0 + c1_pitch;
    draw_toggle_row(
        p,
        state,
        ix,
        t_base,
        inner_w,
        "Minimize Idle Island",
        "Shrink to a slim bar when idle",
        ToggleId::MinimizedIsland,
        Action::ToggleMinimizedIsland,
    );
    draw_toggle_row(
        p,
        state,
        ix,
        t_base + TOGGLE_PITCH,
        inner_w,
        "Expand on Click Only",
        "Open with a click instead of hovering",
        ToggleId::ClickToOpen,
        Action::ToggleClickToOpen,
    );
    draw_toggle_row(
        p,
        state,
        ix,
        t_base + TOGGLE_PITCH * 2.0,
        inner_w,
        "Hide in Fullscreen Apps",
        "Hide the notch automatically in fullscreen apps and videos",
        ToggleId::HideFullscreen,
        Action::ToggleHideFullscreen,
    );
    draw_toggle_row(
        p,
        state,
        ix,
        t_base + TOGGLE_PITCH * 3.0,
        inner_w,
        "Show Liquid Glass Spirit",
        "Show the animated Spirit mascot",
        ToggleId::ShowMascot,
        Action::ToggleShowMascot,
    );
    draw_toggle_row(
        p,
        state,
        ix,
        t_base + TOGGLE_PITCH * 4.0,
        inner_w,
        "Live Progress Arc",
        "Show a live progress ring around the idle badge",
        ToggleId::ProgressArc,
        Action::ToggleProgressArc,
    );
    draw_toggle_row(
        p,
        state,
        ix,
        t_base + TOGGLE_PITCH * 5.0,
        inner_w,
        "Remove Windows App Borders",
        "Removes DWM window borders across Explorer & all apps",
        ToggleId::RemoveWindowsBorders,
        Action::ToggleRemoveWindowsBorders,
    );
    // Frosted/transparency toggle removed: Preferences now always requests the
    // acrylic backdrop, and transparency is governed by Windows itself.

    // Card 3: Background Listeners (h = 196)
    let c3_y = py + c1_h + CARD_GAP + c2_h + CARD_GAP + card_stagger_offset(pane_t, pane_dir, 2);
    let c3_h = 196.0;
    let mod_tog_pitch = 44.0;
    apple_section_card(p, 
        px,
        c3_y,
        pw,
        c3_h,
        16.0,
    );
    p.text(
        "Background Listeners",
        ix,
        c3_y + 25.0,
        13.5,
        Weight::Bold,
        cyno_tk::title(),
    );
    p.text(
        "Clipboard history, lyrics lookup & snapshot output rules",
        ix,
        c3_y + 41.0,
        10.0,
        Weight::Regular,
        cyno_tk::subtitle(),
    );

    draw_toggle_row(
        p,
        state,
        ix,
        c3_y + 54.0,
        inner_w,
        "Watch Clipboard History",
        "Auto-save copied text into Quick Shelf (Local-only, skips password managers)",
        ToggleId::ClipboardWatch,
        Action::ToggleClipboardWatch,
    );
    draw_toggle_row(
        p,
        state,
        ix,
        c3_y + 54.0 + mod_tog_pitch,
        inner_w,
        "Fetch Synced Track Lyrics",
        "Lookup live timestamped lyrics when songs change (uses LRCLIB)",
        ToggleId::LyricsMonitor,
        Action::ToggleLyricsMonitor,
    );
    draw_toggle_row(
        p,
        state,
        ix,
        c3_y + 54.0 + mod_tog_pitch * 2.0,
        inner_w,
        "Copy Captures to Clipboard",
        "Copy screenshot image alongside saving PNG to disk",
        ToggleId::CaptureClipboard,
        Action::ToggleCaptureClipboard,
    );
}

fn draw_motion_pane(
    p: &mut PainterD2D,
    state: &AppState,
    px: f32,
    py: f32,
    pw: f32,
    pane_t: f32,
    pane_dir: f32,
) {
    let ix = px + PAD;
    let inner_w = pw - PAD * 2.0;
    let ctrl_x = px + CTRL_X_OFF;
    let ctrl_w = pw - CTRL_X_OFF - PAD;
    let well_col = cyno_tk::well();

    // Card 1: Zero-Bounce Motion Engine (h = 208)
    let c1_h = 208.0;
    apple_section_card(p, 
        px,
        py,
        pw,
        c1_h,
        16.0,
    );
    p.text(
        "Fluid Motion Engine",
        ix,
        py + 26.0,
        13.5,
        Weight::Bold,
        cyno_tk::title(),
    );
    let hz_sub = format!(
        "Monitor refresh: {} Hz  -  Adaptive pacing drops to 0% CPU when idle",
        state.detected_hz.max(60)
    );
    p.text(&hz_sub, ix, py + 43.0, 10.0, Weight::Regular, cyno_tk::subtitle());

    draw_segmented_row(
        p,
        "FPS Target",
        ix,
        py + 62.0,
        ctrl_x,
        ctrl_w,
        state.fps_cap,
        &[
            ("Auto", 0, Action::SetFpsCap(0)),
            ("60", 60, Action::SetFpsCap(60)),
            ("90", 90, Action::SetFpsCap(90)),
            ("120", 120, Action::SetFpsCap(120)),
        ],
    );

    draw_segmented_row(
        p,
        "Hover Delay",
        ix,
        py + 62.0 + SEG_PITCH,
        ctrl_x,
        ctrl_w,
        state.hover_dwell_speed,
        &[
            (
                "Quick",
                HoverDwellSpeed::Quick,
                Action::SetHoverDwellSpeed(HoverDwellSpeed::Quick),
            ),
            (
                "Normal",
                HoverDwellSpeed::Normal,
                Action::SetHoverDwellSpeed(HoverDwellSpeed::Normal),
            ),
            (
                "Slow",
                HoverDwellSpeed::Slow,
                Action::SetHoverDwellSpeed(HoverDwellSpeed::Slow),
            ),
        ],
    );

    let info_y = py + 150.0;
    p.rrect(ix, info_y, inner_w, 34.0, 9.0, well_col);
    let dot_col = if state.windows_animations_enabled {
        rgba(52, 211, 153, 255)
    } else {
        rgba(251, 191, 36, 235)
    };
    p.circle(ix + 16.0, info_y + 17.0, 3.6, dot_col);
    let anim_banner = if state.windows_animations_enabled {
        "Windows Animation Effects: ON  -  Fluid spring choreography & portal motion active"
    } else {
        "Windows Animation Effects: OFF  -  Motion paused — enable in Windows Accessibility"
    };
    p.text(
        anim_banner,
        ix + 26.0,
        info_y + 21.0,
        9.8,
        Weight::Semibold,
        if state.windows_animations_enabled {
            cyno_tk::accent_hi()
        } else {
            rgba(252, 211, 77, 235)
        },
    );

    // Card 2: Micro-Interactions & Audio Spectrum (h = 172)
    let c2_y = py + c1_h + CARD_GAP + card_stagger_offset(pane_t, pane_dir, 1);
    let c2_h = 172.0;
    apple_section_card(p, 
        px,
        c2_y,
        pw,
        c2_h,
        16.0,
    );
    p.text(
        "Micro-Interactions & Audio Spectrum",
        ix,
        c2_y + 26.0,
        13.5,
        Weight::Bold,
        cyno_tk::title(),
    );
    p.text(
        "Hover glow glides, micro-lift physics & live media spectrum bars",
        ix,
        c2_y + 43.0,
        10.0,
        Weight::Regular,
        cyno_tk::subtitle(),
    );

    draw_toggle_row(
        p,
        state,
        ix,
        c2_y + 62.0,
        inner_w,
        "Hover Micro-Interactions",
        "Smooth hover glow fades, micro-lift & dock indicator glide",
        ToggleId::MicroInteractions,
        Action::ToggleMicroInteractions,
    );
    draw_toggle_row(
        p,
        state,
        ix,
        c2_y + 62.0 + TOGGLE_PITCH,
        inner_w,
        "Audio Spectrum Equalizer",
        "Show lightweight electro bars during active media playback",
        ToggleId::Equalizer,
        Action::ToggleEqualizer,
    );
}

fn draw_notifications_pane(
    p: &mut PainterD2D,
    state: &AppState,
    px: f32,
    py: f32,
    pw: f32,
    pane_t: f32,
    pane_dir: f32,
) {
    let ix = px + PAD;
    let inner_w = pw - PAD * 2.0;
    let ctrl_x = px + CTRL_X_OFF;
    let ctrl_w = pw - CTRL_X_OFF - PAD;
    let well_col = cyno_tk::well();
    let card_gap = CARD_GAP;
    let tog_pitch = 45.0;

    // Card 1: Notch Banner & Fullscreen Rules (h = 208)
    let c1_h = 208.0;
    apple_section_card(p, 
        px,
        py,
        pw,
        c1_h,
        16.0,
    );
    p.text(
        "Notch Banner & Fullscreen Rules",
        ix,
        py + 25.0,
        13.5,
        Weight::Bold,
        cyno_tk::title(),
    );
    p.text(
        "Popup alerts, display duration & fullscreen/borderless game overlay behavior",
        ix,
        py + 41.0,
        10.0,
        Weight::Regular,
        cyno_tk::subtitle(),
    );

    draw_toggle_row(
        p,
        state,
        ix,
        py + 56.0,
        inner_w,
        "Notch Status Notifications",
        "Popup alerts in capsule for system toasts, captures, clipboard & hydration",
        ToggleId::Notifications,
        Action::ToggleNotifications,
    );
    draw_toggle_row(
        p,
        state,
        ix,
        py + 56.0 + tog_pitch,
        inner_w,
        "Overlap Notification Banner in Fullscreen",
        "Show active notification banners on top of fullscreen/borderless games & video",
        ToggleId::NotifOverFullscreen,
        Action::ToggleNotifOverFullscreen,
    );
    draw_segmented_row(
        p,
        "Banner Duration",
        ix,
        py + 158.0,
        ctrl_x,
        ctrl_w,
        state.notification_secs,
        &[
            ("2s", 2, Action::SetNotificationSecs(2)),
            ("4s", 4, Action::SetNotificationSecs(4)),
            ("6s", 6, Action::SetNotificationSecs(6)),
            ("8s", 8, Action::SetNotificationSecs(8)),
        ],
    );

    // Card 2: Windows Notifications Bridge (h = 236)
    let c2_y = py + c1_h + card_gap + card_stagger_offset(pane_t, pane_dir, 1);
    let c2_h = 236.0;
    apple_section_card(p, 
        px,
        c2_y,
        pw,
        c2_h,
        16.0,
    );
    p.text(
        "Windows Notifications Bridge",
        ix,
        c2_y + 25.0,
        13.5,
        Weight::Bold,
        cyno_tk::title(),
    );

    let st_w =
        (p.measure(&state.notif_listener_status, 9.2, Weight::Bold) + 26.0).clamp(104.0, 152.0);
    let st_x = ix + inner_w - st_w;
    let st_y = c2_y + 12.0;
    let is_listening = state.notif_listener_enabled
        && matches!(
            state.notif_listener_status.as_str(),
            "Connected" | "Listening"
        );
    p.rrect(st_x, st_y, st_w, 22.0, 11.0, well_col);
    p.rrect_bevel_stroke(
        st_x,
        st_y,
        st_w,
        22.0,
        11.0,
        1.0,
        if is_listening {
            rgba(56, 189, 248, 110)
        } else {
            rgba(255, 255, 255, 28)
        },
        rgba(255, 255, 255, 12),
    );
    let st_lbl = p.ellipsize(&state.notif_listener_status, 9.2, Weight::Bold, st_w - 14.0);
    p.text_center(
        &st_lbl,
        st_x + st_w * 0.5,
        st_y + 14.5,
        9.2,
        Weight::Bold,
        if is_listening {
            tok::cyan_hi()
        } else {
            cyno_tk::subtitle()
        },
    );

    draw_toggle_row(
        p,
        state,
        ix,
        c2_y + 46.0,
        inner_w,
        "Forward Windows Notifications to CyNotch",
        "Stream real app toast alerts (Discord, WA, Browser) into the island",
        ToggleId::NotifListener,
        Action::ToggleNotifListener,
    );
    let excl_sub = if state.notif_exclusive_mode && state.notif_suppressed_apps > 0 {
        format!(
            "Windows popups silenced ({} apps backed up safely)",
            state.notif_suppressed_apps
        )
    } else {
        "Suppress native Windows toast banners so alerts show in CyNotch only".to_string()
    };
    draw_toggle_row(
        p,
        state,
        ix,
        c2_y + 46.0 + tog_pitch,
        inner_w,
        "Exclusive CyNotch Banners",
        &excl_sub,
        ToggleId::NotifExclusive,
        Action::ToggleNotifExclusive,
    );
    draw_toggle_row(
        p,
        state,
        ix,
        c2_y + 46.0 + tog_pitch * 2.0,
        inner_w,
        "Auto-Clear Action Center",
        "Dismiss forwarded toasts from Windows Action Center after capture",
        ToggleId::NotifAutoClear,
        Action::ToggleNotifAutoClear,
    );

    let bot2_y = c2_y + 192.0;
    let wn_lbl = "Win Notif Settings";
    let tb_lbl = "Test Banner";
    let wn_w = (p.measure(wn_lbl, 9.8, Weight::Bold) + 24.0).clamp(132.0, 176.0);
    let tb_w = (p.measure(tb_lbl, 9.6, Weight::Bold) + 22.0).clamp(90.0, 128.0);
    let wn_x = ix + inner_w - wn_w;
    let tb_x = wn_x - 8.0 - tb_w;
    let footer_max_w = (tb_x - ix - 12.0).max(120.0);
    let footer_txt = if is_listening {
        "Connected — pop-out banners active on incoming toasts"
    } else if state.notif_listener_status == "Permission needed" {
        "Blocked — enable Windows 'Notification access' for CyNotch"
    } else if state.notif_listener_enabled {
        "Connecting Windows 'Notification access' for CyNotch..."
    } else {
        "Requires Windows 'Notification access' permission"
    };
    let footer_ell = p.ellipsize(footer_txt, 9.4, Weight::Regular, footer_max_w);
    p.text(
        &footer_ell,
        ix,
        bot2_y + 17.5,
        9.4,
        Weight::Regular,
        if state.notif_listener_status == "Permission needed" {
            rgba(251, 191, 36, 235)
        } else {
            cyno_tk::subtitle()
        },
    );
    let tb_ht = p.hot_t(tb_x, bot2_y, tb_w, 28.0);
    p.tactile_surface_pill_t(
        tb_x,
        bot2_y,
        tb_w,
        28.0,
        8.5,
        tb_ht,
        Some(rgba(14, 165, 233, 255)),
    );
    p.text_center_shadow_fit(
        "Test Banner",
        tb_x + tb_w * 0.5,
        bot2_y + 18.0 - 0.55 * tb_ht,
        9.6,
        Weight::Bold,
        cyno_tk::title(),
        tb_w - 8.0,
    );
    p.hit(tb_x, bot2_y, tb_w, 28.0, Action::SendTestNotification);

    let wn_ht = p.hot_t(wn_x, bot2_y, wn_w, 28.0);
    p.tactile_surface_pill_t(
        wn_x,
        bot2_y,
        wn_w,
        28.0,
        8.5,
        wn_ht,
        Some(cyno_tk::accent()),
    );
    p.text_center_shadow_fit(
        "Win Notif Settings",
        wn_x + wn_w * 0.5,
        bot2_y + 18.0 - 0.55 * wn_ht,
        9.8,
        Weight::Bold,
        cyno_tk::title(),
        wn_w - 8.0,
    );
    p.hit(wn_x, bot2_y, wn_w, 28.0, Action::OpenWinNotifSettings);

    // Card 3: Notification Chime & Audio (h = 134)
    let c3_y = py + c1_h + card_gap + c2_h + card_gap + card_stagger_offset(pane_t, pane_dir, 2);
    let c3_h = 134.0;
    apple_section_card(p, 
        px,
        c3_y,
        pw,
        c3_h,
        16.0,
    );
    p.text(
        "Notification Chime & Audio",
        ix,
        c3_y + 25.0,
        13.5,
        Weight::Bold,
        cyno_tk::title(),
    );
    p.text(
        "Snapchat pop chime (fixed gentle 25% volume  -  plays once per burst)",
        ix,
        c3_y + 41.0,
        10.0,
        Weight::Regular,
        cyno_tk::subtitle(),
    );

    let active_sound = state.notification_sound;
    let is_muted = active_sound == crate::sound::NotificationSound::Mute;
    let badge_txt = if is_muted {
        "Muted".to_string()
    } else {
        "Fixed 25%".to_string()
    };
    let badge_w = (p.measure(&badge_txt, 9.2, Weight::Bold) + 24.0).clamp(76.0, 140.0);
    let badge_x = ix + inner_w - badge_w;
    let badge_y = c3_y + 12.0;
    p.rrect(badge_x, badge_y, badge_w, 22.0, 11.0, well_col);
    p.rrect_bevel_stroke(
        badge_x,
        badge_y,
        badge_w,
        22.0,
        11.0,
        1.0,
        if is_muted {
            rgba(255, 255, 255, 28)
        } else {
            rgba(192, 132, 252, 120)
        },
        rgba(255, 255, 255, 12),
    );
    p.text_center_fit(
        &badge_txt,
        badge_x + badge_w * 0.5,
        badge_y + 14.5,
        9.2,
        Weight::Bold,
        if is_muted {
            cyno_tk::subtitle()
        } else {
            cyno_tk::accent_hi()
        },
        badge_w - 12.0,
    );

    // Two sound selection chips: [Mute] [Snapchat Pop (25%)]
    let well_y = c3_y + 54.0;
    let well_h = 30.0;
    p.rrect(ix, well_y, inner_w, well_h, 9.0, well_col);

    let sounds = crate::sound::NotificationSound::ALL;
    let pad_in = 3.0;
    let gap = 6.0;
    let pill_w =
        (inner_w - pad_in * 2.0 - gap * (sounds.len() as f32 - 1.0)) / (sounds.len() as f32);
    let pill_h = well_h - pad_in * 2.0;
    for (idx, &snd) in sounds.iter().enumerate() {
        let sx = ix + pad_in + idx as f32 * (pill_w + gap);
        let sy = well_y + pad_in;
        let selected = snd == active_sound;
        let ht = p.hot_t(sx, sy, pill_w, pill_h);
        if selected {
            p.luminous_pill_button_t(
                sx,
                sy,
                pill_w,
                pill_h,
                7.0,
                cyno_tk::accent_deep(),
                cyno_tk::accent(),
                cyno_tk::accent_hi(),
                ht,
            );
        } else if ht > 0.01 {
            p.rrect(
                sx,
                sy,
                pill_w,
                pill_h,
                7.0,
                rgba(255, 255, 255, (20.0 * ht) as u8),
            );
        }
        let chip_lbl = match snd {
            crate::sound::NotificationSound::Mute => "Mute (Silent)",
            crate::sound::NotificationSound::Snapchat => "Snapchat Pop (25%)",
        };
        p.text_center_fit(
            chip_lbl,
            sx + pill_w * 0.5,
            sy + 16.0 - 0.45 * ht,
            9.6,
            if selected {
                Weight::Bold
            } else {
                Weight::Semibold
            },
            if selected {
                cyno_tk::title()
            } else {
                cyno_tk::subtitle()
            },
            pill_w - 6.0,
        );
        p.hit(sx, sy, pill_w, pill_h, Action::SetNotificationSound(snd));
    }

    // Footer row: rule hint + [▶ Test Sound] button
    let bot3_y = c3_y + 92.0;
    let ts_lbl = "▶ Test Sound";
    let ts_w = (p.measure(ts_lbl, 9.8, Weight::Bold) + 26.0).clamp(108.0, 146.0);
    let ts_x = ix + inner_w - ts_w;
    let hint_max_w = (ts_x - ix - 12.0).max(120.0);
    let hint_txt = if is_muted {
        "Muted — Windows & CyNotch notification sounds are silenced"
    } else if state.should_mute_windows_notif_sound() {
        "Windows toast sound auto-muted; plays Snapchat pop once per burst"
    } else {
        "Plays Snapchat pop once per burst (follows Mute & Fullscreen rules)"
    };
    let hint_ell = p.ellipsize(hint_txt, 9.4, Weight::Regular, hint_max_w);
    p.text(
        &hint_ell,
        ix,
        bot3_y + 17.5,
        9.4,
        Weight::Regular,
        cyno_tk::subtitle(),
    );

    let ts_ht = p.hot_t(ts_x, bot3_y, ts_w, 28.0);
    p.tactile_surface_pill_t(
        ts_x,
        bot3_y,
        ts_w,
        28.0,
        8.5,
        ts_ht,
        Some(if is_muted {
            rgba(255, 255, 255, 50)
        } else {
            cyno_tk::accent()
        }),
    );
    p.text_center_shadow_fit(
        ts_lbl,
        ts_x + ts_w * 0.5,
        bot3_y + 18.0 - 0.55 * ts_ht,
        9.8,
        Weight::Bold,
        if is_muted {
            cyno_tk::subtitle()
        } else {
            cyno_tk::title()
        },
        ts_w - 8.0,
    );
    p.hit(ts_x, bot3_y, ts_w, 28.0, Action::TestNotificationSound);
}

fn draw_system_pane(
    p: &mut PainterD2D,
    state: &AppState,
    px: f32,
    py: f32,
    pw: f32,
    pane_t: f32,
    pane_dir: f32,
) {
    let ix = px + PAD;
    let inner_w = pw - PAD * 2.0;
    let well_col = cyno_tk::well();
    let card_gap = CARD_GAP;

    // Card 1: Mem Reduct Engine (h = 268, Safe Trim profile)
    let c1_h = 268.0;
    apple_section_card(p, 
        px,
        py,
        pw,
        c1_h,
        16.0,
    );
    p.text(
        "Mem Reduct Engine",
        ix,
        py + 24.5,
        13.5,
        Weight::Bold,
        cyno_tk::title(),
    );

    let is_admin = state.telemetry.has_admin_privileges;
    let priv_w = 118.0;
    let priv_h = 22.0;
    let priv_x = ix + inner_w - priv_w;
    let priv_y = py + 11.0;
    p.rrect(
        priv_x,
        priv_y,
        priv_w,
        priv_h,
        11.0,
        if is_admin {
            rgba(124, 58, 237, 50)
        } else {
            well_col
        },
    );
    p.rrect_bevel_stroke(
        priv_x,
        priv_y,
        priv_w,
        priv_h,
        11.0,
        1.0,
        if is_admin {
            rgba(196, 148, 255, 135)
        } else {
            rgba(235, 230, 255, 28)
        },
        rgba(235, 230, 255, 14),
    );
    p.text_center(
        if is_admin {
            "Elevated (Admin)"
        } else {
            "Standard (User)"
        },
        priv_x + priv_w / 2.0,
        priv_y + 14.5,
        9.4,
        Weight::Bold,
        if is_admin {
            cyno_tk::accent_mist()
        } else {
            cyno_tk::subtitle()
        },
    );

    // 3-Pool Telemetry Summary Well
    let well_y = py + 41.0;
    let well_h = 30.0;
    p.rrect(ix, well_y, inner_w, well_h, 8.5, well_col);
    let pool_cw = inner_w / 3.0;
    let phys_txt = format!(
        "Phys {:.1}/{:.1}G ({:.0}%)",
        state.telemetry.memory_used_gb,
        state.telemetry.memory_total_gb,
        state.telemetry.memory_percent
    );
    let page_txt = format!(
        "Page {:.1}/{:.1}G ({:.0}%)",
        state.telemetry.pagefile_used_gb,
        state.telemetry.pagefile_total_gb,
        state.telemetry.pagefile_percent
    );
    let sys_txt = format!(
        "SysCache {:.0} MB ({:.0}%)",
        state.telemetry.sys_cache_mb, state.telemetry.sys_cache_percent
    );
    p.text_center(
        &phys_txt,
        ix + pool_cw * 0.5,
        well_y + 19.0,
        9.8,
        Weight::Semibold,
        cyno_tk::title(),
    );
    p.rrect(
        ix + pool_cw,
        well_y + 7.0,
        1.0,
        well_h - 14.0,
        0.0,
        rgba(255, 255, 255, 24),
    );
    p.text_center(
        &page_txt,
        ix + pool_cw * 1.5,
        well_y + 19.0,
        9.8,
        Weight::Semibold,
        cyno_tk::accent_hi(),
    );
    p.rrect(
        ix + pool_cw * 2.0,
        well_y + 7.0,
        1.0,
        well_h - 14.0,
        0.0,
        rgba(255, 255, 255, 24),
    );
    p.text_center(
        &sys_txt,
        ix + pool_cw * 2.5,
        well_y + 19.0,
        9.8,
        Weight::Semibold,
        cyno_tk::accent_mist(),
    );

    // Auto Clean toggle with de-jargonized Safe Trim description
    draw_toggle_row(
        p,
        state,
        ix,
        py + 80.0,
        inner_w,
        "Auto Clean",
        "Safe Trim: frees unused RAM safely  -  keeps apps & tabs intact",
        ToggleId::AutoClean,
        Action::ToggleAutoClean,
    );

    let ctrl_x = px + 154.0;
    let ctrl_w = pw - 154.0 - PAD;
    draw_segmented_row(
        p,
        "Clean Above",
        ix,
        py + 132.0,
        ctrl_x,
        ctrl_w,
        state.mem_reduct.when_above_pct,
        &[
            ("Disable", 0, Action::SetCleanThreshold(0)),
            ("60%", 60, Action::SetCleanThreshold(60)),
            ("70%", 70, Action::SetCleanThreshold(70)),
            ("80%", 80, Action::SetCleanThreshold(80)),
            ("85%", 85, Action::SetCleanThreshold(85)),
            ("90%", 90, Action::SetCleanThreshold(90)),
        ],
    );
    draw_segmented_row(
        p,
        "Clean Every",
        ix,
        py + 168.0,
        ctrl_x,
        ctrl_w,
        state.mem_reduct.every_mins,
        &[
            ("Disable", 0, Action::SetCleanInterval(0)),
            ("5m", 5, Action::SetCleanInterval(5)),
            ("15m", 15, Action::SetCleanInterval(15)),
            ("30m", 30, Action::SetCleanInterval(30)),
            ("60m", 60, Action::SetCleanInterval(60)),
            ("90m", 90, Action::SetCleanInterval(90)),
        ],
    );

    // Bottom Status + Clean Memory CTA + Progress Bar
    let act_row_y = py + 208.0;
    let cta_w = 136.0;
    let cta_h = 28.0;
    let cta_x = ix + inner_w - cta_w;
    let status_ell = p.ellipsize(
        &state.mem_reduct.last_cleaned_status,
        10.2,
        Weight::Regular,
        inner_w - cta_w - 16.0,
    );
    p.text(
        &status_ell,
        ix,
        act_row_y + 18.0,
        10.2,
        Weight::Regular,
        cyno_tk::subtitle(),
    );

    let cta_ht = p.hot_t(cta_x, act_row_y, cta_w, cta_h);
    p.luminous_pill_button_t(
        cta_x,
        act_row_y,
        cta_w,
        cta_h,
        9.0,
        cyno_tk::accent_deep(),
        cyno_tk::accent(),
        cyno_tk::accent_hi(),
        cta_ht,
    );
    let cta_lbl = if state.mem_reduct.is_purging {
        "Cleaning..."
    } else {
        "Clean Memory"
    };
    p.text_center_shadow(
        cta_lbl,
        cta_x + cta_w / 2.0,
        act_row_y + 18.0 - 0.7 * cta_ht,
        10.6,
        Weight::Bold,
        cyno_tk::title(),
    );
    p.hit(cta_x, act_row_y, cta_w, cta_h, Action::PurgeRam);

    let bar_pct = (state.telemetry.memory_percent / 100.0).clamp(0.0, 1.0);
    p.glowing_striped_bar(
        ix,
        py + 246.0,
        inner_w,
        6.0,
        bar_pct,
        cyno_tk::accent_deep(),
        cyno_tk::accent_mist(),
    );

    // Card 2: OS Integration & Maintenance (h = 162)
    let c2_y = py + c1_h + card_gap + card_stagger_offset(pane_t, pane_dir, 1);
    let c2_h = 162.0;
    apple_section_card(p, 
        px,
        c2_y,
        pw,
        c2_h,
        16.0,
    );
    p.text(
        "OS Integration & Maintenance",
        ix,
        c2_y + 24.5,
        13.5,
        Weight::Bold,
        cyno_tk::title(),
    );

    let tile_y = c2_y + 40.0;
    let tile_h = 56.0;
    let t_gap = 12.0;
    let tile_w = (inner_w - t_gap) / 2.0;
    let os_tiles = [
        (
            "Autostart",
            "Launch at login",
            ToggleId::Autostart,
            Action::ToggleAutostart,
        ),
        (
            "Action SFX",
            "Purge & capture cues",
            ToggleId::Chime,
            Action::ToggleChime,
        ),
    ];

    for (i, &(title, sub, tid, act)) in os_tiles.iter().enumerate() {
        let tx = ix + (i as f32) * (tile_w + t_gap);
        let ht = p.hot_t(tx, tile_y, tile_w, tile_h);
        let dy = -0.8 * ht;
        if ht > 0.02 {
            p.rrect(
                tx,
                tile_y + dy,
                tile_w,
                tile_h,
                10.0,
                fade(rgba(255, 255, 255, 16), ht),
            );
        }
        p.rrect(
            tx + 6.0,
            tile_y + tile_h - 1.0,
            tile_w - 12.0,
            1.0,
            0.0,
            rgba(255, 255, 255, 11),
        );
        p.text(
            title,
            tx + 10.0,
            tile_y + 21.5 + dy,
            11.2,
            Weight::Bold,
            cyno_tk::title(),
        );
        let st = switch_val(state, tid);
        p.draw_toggle_switch(tx + tile_w - 46.0, tile_y + 9.0 + dy * 0.5, 38.0, 18.0, st, ht);
        p.text(
            sub,
            tx + 10.0,
            tile_y + 41.5 + dy,
            9.6,
            Weight::Regular,
            cyno_tk::subtitle(),
        );
        p.hit(tx, tile_y, tile_w, tile_h, act);
    }

    let act_y = c2_y + 108.0;
    let b_h = 34.0;

    let rd_x = ix;
    let rd_ht = p.hot_t(rd_x, act_y, tile_w, b_h);
    p.tactile_surface_pill_t(rd_x, act_y, tile_w, b_h, 9.5, rd_ht, None);
    p.text_center(
        "Reset All Defaults",
        rd_x + tile_w / 2.0,
        act_y + 21.0 - 0.55 * rd_ht,
        10.4,
        Weight::Semibold,
        lerp_color(tok::text_soft(), cyno_tk::title(), rd_ht),
    );
    p.hit(rd_x, act_y, tile_w, b_h, Action::ResetAllSettings);

    let q_x = rd_x + tile_w + t_gap;
    let q_ht = p.hot_t(q_x, act_y, tile_w, b_h);
    p.tactile_surface_pill_t(
        q_x,
        act_y,
        tile_w,
        b_h,
        9.5,
        q_ht,
        Some(rgba(220, 38, 38, 255)),
    );
    p.text_center_shadow(
        "Exit CyNotch",
        q_x + tile_w / 2.0,
        act_y + 21.0 - 0.55 * q_ht,
        10.6,
        Weight::Bold,
        cyno_tk::title(),
    );
    p.hit(q_x, act_y, tile_w, b_h, Action::Quit);

    // Card 3: Global Hotkeys (h = 172)
    let c3_y = c2_y + c2_h + card_gap + card_stagger_offset(pane_t, pane_dir, 2)
        - card_stagger_offset(pane_t, pane_dir, 1);
    let c3_h = 172.0;
    apple_section_card(p, px, c3_y, pw, c3_h, 16.0);
    p.text(
        "Global Hotkeys",
        ix,
        c3_y + 22.5,
        13.5,
        Weight::Bold,
        cyno_tk::title(),
    );
    let (sub_txt, sub_col) = if let Some(ref err) = state.hotkey_error {
        (err.as_str(), rgba(251, 191, 36, 240))
    } else {
        (
            "Click a shortcut to record, Esc to cancel",
            cyno_tk::subtitle(),
        )
    };
    p.text(sub_txt, ix, c3_y + 38.5, 9.8, Weight::Regular, sub_col);

    for (idx, hk) in HotkeyAction::ALL.into_iter().enumerate() {
        let ry = c3_y + 50.0 + (idx as f32) * 38.0;
        let row_h = 33.0;
        p.rrect(
            ix,
            ry,
            inner_w,
            row_h,
            9.0,
            rgba(255, 255, 255, 10),
        );
        p.text(
            hk.label(),
            ix + 12.0,
            ry + 20.5,
            11.2,
            Weight::Semibold,
            cyno_tk::title(),
        );

        let has_conflict = state.hotkey_conflicts[hk.index()];
        if has_conflict {
            let lbl_w = p.measure(hk.label(), 11.2, Weight::Semibold);
            let cx = ix + 12.0 + lbl_w + 8.0;
            let cw = 54.0;
            let cy = ry + 7.5;
            p.rrect(cx, cy, cw, 18.0, 9.0, rgba(245, 158, 11, 42));
            p.rrect_stroke(cx, cy, cw, 18.0, 9.0, 1.0, rgba(245, 158, 11, 150));
            p.text_center(
                "Conflict",
                cx + cw * 0.5,
                cy + 12.2,
                8.8,
                Weight::Bold,
                rgba(252, 211, 77, 255),
            );
        }

        let reset_w = 50.0;
        let clear_w = 48.0;
        let key_w = 136.0;
        let btn_h = 24.0;
        let by = ry + 4.5;

        let rx = ix + inner_w - reset_w - 8.0;
        let r_ht = p.hot_t(rx, by, reset_w, btn_h);
        p.tactile_surface_pill_t(rx, by, reset_w, btn_h, 7.5, r_ht, None);
        p.text_center(
            "Reset",
            rx + reset_w * 0.5,
            by + 15.5,
            9.6,
            Weight::Semibold,
            lerp_color(cyno_tk::subtitle(), cyno_tk::title(), r_ht),
        );
        p.hit(rx, by, reset_w, btn_h, Action::ResetHotkey(hk));

        let clx = rx - clear_w - 6.0;
        let cl_ht = p.hot_t(clx, by, clear_w, btn_h);
        p.tactile_surface_pill_t(clx, by, clear_w, btn_h, 7.5, cl_ht, None);
        p.text_center(
            "Clear",
            clx + clear_w * 0.5,
            by + 15.5,
            9.6,
            Weight::Semibold,
            lerp_color(cyno_tk::subtitle(), cyno_tk::title(), cl_ht),
        );
        p.hit(clx, by, clear_w, btn_h, Action::ClearHotkey(hk));

        let kx = clx - key_w - 8.0;
        let is_rec = state.hotkey_recording == Some(hk);
        let k_ht = p.hot_t(kx, by, key_w, btn_h);
        let rec_tint = if is_rec {
            Some(cyno_tk::accent())
        } else if has_conflict {
            Some(rgba(217, 119, 6, 255))
        } else {
            None
        };
        p.tactile_surface_pill_t(kx, by, key_w, btn_h, 7.5, k_ht.max(if is_rec { 0.7 } else { 0.0 }), rec_tint);
        let key_lbl = if is_rec {
            "Press keys...".to_string()
        } else {
            state.hotkeys.label_for(hk)
        };
        let k_col = if is_rec {
            cyno_tk::accent_mist()
        } else if state.hotkeys.get(hk).is_none() {
            cyno_tk::subtitle()
        } else {
            cyno_tk::title()
        };
        p.text_center_fit(
            &key_lbl,
            kx + key_w * 0.5,
            by + 15.5,
            9.8,
            Weight::Semibold,
            k_col,
            key_w - 10.0,
        );
        p.hit(kx, by, key_w, btn_h, Action::StartRecordHotkey(hk));
    }
}
