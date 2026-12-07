//! The Win32 frame, copied from Windows Terminal's `NonClientIslandWindow`.
//!
//! The left, right and bottom resize zones stay in the invisible frame outside the
//! client area. Only the top of the frame is removed. `TabStrip` answers every hit test.
//!
//! No reference to the state lives across a call that can send a message. `RefCell`
//! enforces this: each borrow is short, and a message that finds the state in use takes
//! the default path and names itself in `ShellError::Reentered`.
use crate::menu_host::{MenuRun, MenuStep, PopupMessages, PopupRendererFactory};
use crate::{
    CONTENT_WIDGET, CaptionHit, CardText, ContrastColors, FrameMode, ShellError, ShellEvent,
    ShellTokens, Tab, TabId, TabStrip, card_delay_ms, card_size, draw_card, maximized_insets,
};
use qe_api::motion::{BAR_MENU_START, Clock, FRAME_MS, SUBMENU_START};
use qe_api::{
    Color, CommandId, Dip, DisplayList, DrawCommand, Handled, InputEvent, InputKind, Modifiers,
    MouseButton, MouseCursor, PixelRect, Point, Rect as ApiRect, Renderer, TextMeasurer, Theme,
    ThemeKind, View, ViewContext, ViewRequest, Widget, WidgetId, WidgetRole, WidgetStates,
};
use qe_ui::{
    MENU_LABELS, MenuBar, MenuModel, MenuView, POPUP_DISMISSED_MESSAGE, PopupDismissed,
    PopupWindow, place_popup,
};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::ffi::c_void;
use std::mem::size_of;
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, OnceLock};
use windows::Win32::Foundation::{
    ERROR_CLASS_ALREADY_EXISTS, GetLastError, HWND, LPARAM, LRESULT, POINT, RECT, SetLastError,
    WIN32_ERROR, WPARAM,
};
use windows::Win32::Graphics::Dwm::{
    DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND, DWMWCP_ROUND,
    DwmExtendFrameIntoClientArea, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    BLACK_BRUSH, BeginPaint, COLOR_GRAYTEXT, COLOR_HIGHLIGHT, COLOR_HIGHLIGHTTEXT, COLOR_WINDOW,
    COLOR_WINDOWTEXT, ClientToScreen, EndPaint, FillRect, GetMonitorInfoW, GetStockObject,
    GetSysColor, HBRUSH, InvalidateRect, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
    PAINTSTRUCT, SYS_COLOR_INDEX, ScreenToClient, UpdateWindow,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use windows::Win32::UI::Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW};
use windows::Win32::UI::Controls::{MARGINS, WM_MOUSELEAVE};
use windows::Win32::UI::HiDpi::{
    AdjustWindowRectExForDpi, AreDpiAwarenessContextsEqual,
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow, GetSystemMetricsForDpi,
    GetThreadDpiAwarenessContext, SetProcessDpiAwarenessContext, SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::Input::Ime::{
    CPS_CANCEL, GCS_COMPSTR, GCS_CURSORPOS, GCS_RESULTSTR, IME_COMPOSITION_STRING,
    ImmGetCompositionStringW, ImmGetContext, ImmNotifyIME, ImmReleaseContext, NI_COMPOSITIONSTR,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, SetFocus, TME_LEAVE, TME_NONCLIENT, TRACKMOUSEEVENT,
    TrackMouseEvent, VK_CONTROL, VK_F10, VK_F11, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
};
use windows::Win32::UI::Shell::{
    ABE_BOTTOM, ABE_LEFT, ABE_RIGHT, ABE_TOP, ABM_GETAUTOHIDEBAREX, ABM_GETSTATE, ABS_AUTOHIDE,
    APPBARDATA,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, PCWSTR, w};

/// The most problems a window keeps. Later distinct ones still reach the owner.
const PROBLEM_LIMIT: usize = 64;
/// Terminal's `AutohideTaskbarSize`: a maximized window leaves this many pixels free on
/// the auto-hide taskbar's edge, so that the pointer can reach and reveal the taskbar.
pub const AUTOHIDE_TASKBAR_PX: i32 = 2;

/// A failure a test can force, because these calls do not fail on their own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TestFault {
    /// `create_with` fails after the window exists.
    AfterCreate,
    /// `SetWindowPos` fails on the way into full screen.
    FullScreenMove,
    /// Every `WM_MOVE` counts as a move to another monitor.
    MoveChangesMonitor,
    /// `WM_CREATE` returns -1, so that Windows destroys the window inside
    /// `CreateWindowExW`, which then fails.
    FailWmCreate,
}

/// How a new window starts.
#[derive(Clone, Copy, Debug, Default)]
pub struct WindowConfig {
    pub cell_width: f32,
    pub line_height: f32,
    /// For tests: this DPI takes the place of the monitor's, from the first message on.
    pub fake_dpi: Option<u32>,
    /// For tests: `WM_SYSCOMMAND` is listed in `system_commands` and stops there, so that
    /// a hidden window never shows. The real `SendMessageW` still runs. Messages that
    /// reach `DefWindowProcW` are listed in `default_messages`.
    pub record_system_commands: bool,
    /// For tests.
    pub fault: Option<TestFault>,
}

/// What a key in the table does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShellAction {
    NewTab,
    ToggleFullScreen,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyBinding {
    pub virtual_key: u16,
    pub modifiers: Modifiers,
    pub action: ShellAction,
}
/// The keys the window acts on by itself. Parity row W08 says keys can change, and M8
/// owns the real table: it replaces this one with `ShellHandle::set_key_table`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyTable {
    pub bindings: Vec<KeyBinding>,
}
impl Default for KeyTable {
    fn default() -> Self {
        Self {
            bindings: vec![
                KeyBinding {
                    virtual_key: 0x54,
                    modifiers: Modifiers {
                        ctrl: true,
                        ..Default::default()
                    },
                    action: ShellAction::NewTab,
                },
                KeyBinding {
                    virtual_key: VK_F11.0,
                    modifiers: Modifiers::default(),
                    action: ShellAction::ToggleFullScreen,
                },
            ],
        }
    }
}
impl KeyTable {
    fn action(&self, virtual_key: u16, modifiers: Modifiers) -> Option<ShellAction> {
        self.bindings
            .iter()
            .find(|b| b.virtual_key == virtual_key && b.modifiers == modifiers)
            .map(|b| b.action)
    }
}

/// What the owner gets to paint the text area with.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ContentFrame {
    pub rect: ApiRect,
    pub theme: Theme,
}

/// The timer id of `ViewRequest::RequestTimer`, which fires once.
pub const VIEW_TIMER: u32 = u32::MAX;

/// Which edges of a monitor hold an auto-hide taskbar.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AutoHideEdges {
    pub top: bool,
    pub bottom: bool,
    pub left: bool,
    pub right: bool,
}
/// Shrinks a maximized client rectangle on each edge with an auto-hide taskbar.
pub fn apply_autohide(mut rect: RECT, edges: AutoHideEdges) -> RECT {
    if edges.top {
        rect.top += AUTOHIDE_TASKBAR_PX;
    }
    if edges.bottom {
        rect.bottom -= AUTOHIDE_TASKBAR_PX;
    }
    if edges.left {
        rect.left += AUTOHIDE_TASKBAR_PX;
    }
    if edges.right {
        rect.right -= AUTOHIDE_TASKBAR_PX;
    }
    rect
}

/// Turns the result of reading `AppsUseLightTheme` into "is dark". A missing value is
/// the normal light case. Any other failure is a problem to report.
pub fn theme_from_status(status: u32, value: u32) -> Result<bool, ShellError> {
    match status {
        0 => Ok(value == 0),
        2 => Ok(false),
        status => Err(ShellError::ThemeRead { status }),
    }
}

fn win32(call: &'static str, error: windows::core::Error) -> ShellError {
    ShellError::Win32 {
        call,
        message: error.to_string(),
    }
}
fn dwm(call: &'static str, error: windows::core::Error) -> ShellError {
    ShellError::Dwm {
        call,
        message: error.to_string(),
    }
}
fn renderer_error(stage: &'static str, error: qe_api::RenderError) -> ShellError {
    ShellError::Renderer {
        stage,
        message: error.message,
    }
}
fn read_dark() -> Result<bool, ShellError> {
    let mut value = 1u32;
    let mut size = size_of::<u32>() as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut value as *mut u32).cast()),
            Some(&mut size),
        )
    };
    theme_from_status(status.0, value)
}
/// A `COLORREF` is 0x00BBGGRR.
pub fn color_from_colorref(value: u32) -> Color {
    Color::rgb(value as u8, (value >> 8) as u8, (value >> 16) as u8)
}
fn system_color(index: SYS_COLOR_INDEX) -> Color {
    color_from_colorref(unsafe { GetSysColor(index) })
}
fn read_contrast() -> Result<Option<ContrastColors>, ShellError> {
    let mut info = HIGHCONTRASTW {
        cbSize: size_of::<HIGHCONTRASTW>() as u32,
        ..Default::default()
    };
    unsafe {
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            info.cbSize,
            Some((&mut info as *mut HIGHCONTRASTW).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    }
    .map_err(|e| win32("SystemParametersInfoW", e))?;
    if info.dwFlags.0 & HCF_HIGHCONTRASTON.0 == 0 {
        return Ok(None);
    }
    Ok(Some(ContrastColors {
        window: system_color(COLOR_WINDOW),
        window_text: system_color(COLOR_WINDOWTEXT),
        highlight: system_color(COLOR_HIGHLIGHT),
        highlight_text: system_color(COLOR_HIGHLIGHTTEXT),
        gray_text: system_color(COLOR_GRAYTEXT),
    }))
}
/// True when Windows' "Animation effects" setting is off. If the call fails, the problem is
/// reported and motion stays on, as it does by default.
fn read_animation_off() -> Result<bool, ShellError> {
    let mut animate = BOOL(1);
    unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some((&raw mut animate).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    }
    .map_err(|e| win32("SystemParametersInfoW", e))?;
    Ok(!animate.as_bool())
}
fn build_theme(dark: bool, contrast: Option<ContrastColors>) -> Theme {
    let mut theme = Theme::new(if dark {
        ThemeKind::Dark
    } else {
        ThemeKind::Light
    });
    if let Some(c) = contrast {
        theme.text_background = c.window;
        theme.tab_background = c.window;
        theme.tab_selected = c.highlight;
        // `qe-ui` reads text on the highlight color from here, as `SystemPalette::theme` sets it.
        theme.map_box_fill = c.highlight_text;
        theme.text = c.window_text;
        theme.dim_text = c.window_text;
        theme.border = c.window_text;
    }
    theme
}
fn ensure_dpi_awareness() -> Result<(), ShellError> {
    let current = unsafe { GetThreadDpiAwarenessContext() };
    let already = unsafe {
        AreDpiAwarenessContextsEqual(current, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)
    };
    if already.as_bool() {
        return Ok(());
    }
    if let Err(process) =
        unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) }
    {
        // Windows refuses this once a process has its awareness, as in some accounts. The
        // window lives on this thread, so the thread's awareness gives the same window.
        let before =
            unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        if before.is_invalid() {
            return Err(win32("SetProcessDpiAwarenessContext", process));
        }
    }
    Ok(())
}
fn class_registration_ok(atom: u16, error: u32) -> bool {
    atom != 0 || error == ERROR_CLASS_ALREADY_EXISTS.0
}
fn xy(l: LPARAM) -> POINT {
    POINT {
        x: i32::from(l.0 as i16),
        y: i32::from((l.0 >> 16) as i16),
    }
}
fn is_down(key: i32) -> bool {
    unsafe { GetKeyState(key) < 0 }
}
fn modifiers() -> Modifiers {
    Modifiers {
        ctrl: is_down(i32::from(VK_CONTROL.0)),
        alt: is_down(i32::from(VK_MENU.0)),
        shift: is_down(i32::from(VK_SHIFT.0)),
        win: is_down(i32::from(VK_LWIN.0)) || is_down(i32::from(VK_RWIN.0)),
    }
}
fn cursor_id(cursor: MouseCursor) -> PCWSTR {
    match cursor {
        MouseCursor::Arrow => IDC_ARROW,
        MouseCursor::IBeam => IDC_IBEAM,
        MouseCursor::Hand => IDC_HAND,
        MouseCursor::SizeHorizontal => IDC_SIZEWE,
        MouseCursor::SizeVertical => IDC_SIZENS,
        MouseCursor::Wait => IDC_WAIT,
    }
}
fn button_bit(button: MouseButton) -> u8 {
    match button {
        MouseButton::Left => 1,
        MouseButton::Middle => 2,
        MouseButton::Right => 4,
        MouseButton::X1 => 8,
        MouseButton::X2 => 16,
    }
}
/// Terminal's `_GetTopBorderHeight`: 1 pixel, and none when maximized or full screen.
pub fn top_border_height(mode: FrameMode) -> i32 {
    i32::from(mode == FrameMode::Restored)
}
fn is_caption_code(code: usize) -> bool {
    let code = code as u32;
    code == HTMINBUTTON || code == HTMAXBUTTON || code == HTCLOSE
}
/// The top row's non-client answers. The middle button has no job on any of them.
fn is_top_row_code(code: usize) -> bool {
    let code = code as u32;
    is_caption_code(code as usize) || matches!(code, HTCAPTION | HTTOP | HTTOPLEFT | HTTOPRIGHT)
}
fn hit_code(hit: CaptionHit, mode: FrameMode) -> u32 {
    match hit {
        CaptionHit::Close => HTCLOSE,
        // Snap Layouts opens from this answer, as Microsoft's guidance requires.
        CaptionHit::Maximize => HTMAXBUTTON,
        CaptionHit::Minimize => HTMINBUTTON,
        CaptionHit::ResizeTop => HTTOP,
        // A full-screen window does not move.
        CaptionHit::Drag if mode != FrameMode::FullScreen => HTCAPTION,
        _ => HTCLIENT,
    }
}

type AppBarMessage = unsafe extern "system" fn(u32, *mut APPBARDATA) -> usize;
/// `shell32` is heavy and only a maximized window needs it, so it loads on first use.
fn app_bar_message() -> Result<AppBarMessage, ShellError> {
    static FUNCTION: OnceLock<Result<usize, ShellError>> = OnceLock::new();
    let address = FUNCTION.get_or_init(|| unsafe {
        let module = LoadLibraryW(w!("shell32.dll")).map_err(|e| win32("LoadLibraryW", e))?;
        GetProcAddress(module, windows::core::s!("SHAppBarMessage"))
            .map(|f| f as usize)
            .ok_or_else(|| ShellError::Win32 {
                call: "GetProcAddress",
                message: "SHAppBarMessage is missing".into(),
            })
    });
    address
        .clone()
        .map(|a| unsafe { std::mem::transmute::<*const c_void, AppBarMessage>(a as *const c_void) })
}
fn autohide_edges(hwnd: HWND) -> Result<AutoHideEdges, ShellError> {
    let send = app_bar_message()?;
    let mut data = APPBARDATA {
        cbSize: size_of::<APPBARDATA>() as u32,
        ..Default::default()
    };
    if unsafe { send(ABM_GETSTATE, &mut data) } as u32 & ABS_AUTOHIDE == 0 {
        return Ok(AutoHideEdges::default());
    }
    let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
        return Err(ShellError::Win32 {
            call: "GetMonitorInfoW",
            message: "it returned false".into(),
        });
    }
    let has = |edge: u32| {
        let mut data = APPBARDATA {
            cbSize: size_of::<APPBARDATA>() as u32,
            uEdge: edge,
            rc: info.rcMonitor,
            ..Default::default()
        };
        unsafe { send(ABM_GETAUTOHIDEBAREX, &mut data) != 0 }
    };
    Ok(AutoHideEdges {
        top: has(ABE_TOP),
        bottom: has(ABE_BOTTOM),
        left: has(ABE_LEFT),
        right: has(ABE_RIGHT),
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tracking {
    None,
    Client,
    NonClient,
}
struct SavedFrame {
    style: isize,
    placement: WINDOWPLACEMENT,
    was_maximized: bool,
}
/// `Renderer` has no call for the monitor's text settings, and `BitmapRenderer` lives in a
/// crate this one cannot name. So the owner gives a function for its own renderer type.
pub type TextSettingsRefresh<R> = fn(&mut R, *mut c_void) -> Result<bool, qe_api::RenderError>;
trait RendererHolder {
    fn renderer(&mut self) -> &mut dyn Renderer;
    fn refresh(&mut self, hwnd: *mut c_void) -> Result<bool, qe_api::RenderError>;
}
struct WithRefresh<R> {
    renderer: R,
    refresh: TextSettingsRefresh<R>,
}
impl<R: Renderer> RendererHolder for WithRefresh<R> {
    fn renderer(&mut self) -> &mut dyn Renderer {
        &mut self.renderer
    }
    fn refresh(&mut self, hwnd: *mut c_void) -> Result<bool, qe_api::RenderError> {
        (self.refresh)(&mut self.renderer, hwnd)
    }
}
/// `create` and `create_with` have no refresh function: text keeps the settings it has.
impl RendererHolder for Box<dyn Renderer> {
    fn renderer(&mut self) -> &mut dyn Renderer {
        self.as_mut()
    }
    fn refresh(&mut self, _hwnd: *mut c_void) -> Result<bool, qe_api::RenderError> {
        Ok(false)
    }
}
struct State {
    strip: TabStrip,
    menu_bar: MenuBar,
    renderer: Box<dyn RendererHolder>,
    measurer: Box<dyn TextMeasurer>,
    theme: Theme,
    dark: bool,
    contrast: Option<ContrastColors>,
    needs_draw: bool,
    /// Some part of the window other than the moving top row waits to be drawn. Only an
    /// animation frame leaves this false, and it then skips the text painter.
    needs_painter: bool,
    size: (u32, u32),
    client_dips: (f32, f32),
    saved: Option<SavedFrame>,
    commands: Vec<u32>,
    content_cursor: MouseCursor,
    list: DisplayList,
}
/// What the bar asks of the owner after an event, and the rule that only one of the bar
/// and the row has the keyboard.
fn bar_results(
    state: &mut State,
    was_focused: bool,
    ctx: &mut ViewContext,
    events: &mut Vec<ShellEvent>,
) {
    if let Some((index, anchor)) = state.menu_bar.take_open_request() {
        events.push(ShellEvent::OpenMenuGroup(index, anchor));
    }
    let focused = state.menu_bar.focused().is_some();
    if was_focused && !focused {
        events.push(ShellEvent::FocusContent);
    }
    if focused && state.strip.focused().is_some() {
        state.strip.set_focused(None);
        ctx.invalidate(state.strip.row_rect());
    }
}
impl State {
    fn content_rect(&self) -> ApiRect {
        let row = self.strip.row_rect();
        let top = row.y.0 + row.height.0 + self.theme.menu_bar_height.0;
        ApiRect {
            x: Dip(0.0),
            y: Dip(top),
            width: Dip(self.client_dips.0),
            height: Dip((self.client_dips.1 - top).max(0.0)),
        }
    }
    /// Draws `list`, and the row over it, then copies the rectangle that Windows asked
    /// for. A frame with a problem still ends and still copies: its pixels are valid.
    fn paint(
        &mut self,
        list: Option<(DisplayList, bool)>,
        dc: *mut c_void,
        rect: PixelRect,
    ) -> Vec<ShellError> {
        let mut problems = Vec::new();
        if let Some((mut list, whole)) = list {
            // The top border's row, which `on_paint` then paints black on the window.
            let row = self.strip.row_rect();
            if row.y.0 > 0.0 {
                list.push(DrawCommand::FillRect {
                    rect: ApiRect {
                        x: Dip(0.0),
                        y: Dip(0.0),
                        width: row.width,
                        height: row.y,
                    },
                    color: self.theme.tab_background,
                });
            }
            self.strip
                .draw(&mut list, &self.theme, self.measurer.as_ref());
            if whole {
                self.menu_bar
                    .draw(&mut list, &self.theme, self.measurer.as_ref());
            }
            if let Err(e) = self.renderer.renderer().begin_frame() {
                problems.push(renderer_error("begin_frame", e));
            }
            if let Err(e) = self.renderer.renderer().draw(&list) {
                problems.push(renderer_error("draw", e));
            }
            if let Err(e) = self.renderer.renderer().end_frame() {
                problems.push(renderer_error("end_frame", e));
            }
            self.list = list;
        }
        if let Err(e) = self.renderer.renderer().present_rect(dc, rect) {
            problems.push(renderer_error("present_rect", e));
        }
        problems
    }
}
/// The private message behind `ShellWaker`.
const WM_SHELL_WAKE: u32 = WM_APP + 1;
/// A menu's hover delay before a submenu opens. It stays inside this window.
const MENU_TIMER: u32 = u32::MAX - 1;
/// Runs only while something moves, and is killed in the turn the last thing ends. It stays
/// inside this window, so that no owner wakes for it.
pub const ANIM_TIMER: u32 = u32::MAX - 2;
/// Fires when the pointer has rested on a tab long enough for its hover card.
const CARD_TIMER: u32 = u32::MAX - 3;
/// After a card goes, the next one shows at once for this long, as Chrome's does, so that
/// a pointer passing from tab to tab keeps its card.
const CARD_QUICK_MS: f64 = 300.0;

/// A tab's hover card on screen.
struct CardHost {
    popup: PopupWindow,
    want: CardWant,
    /// The paint handler copies this to the window.
    _renderer: Rc<RefCell<Box<dyn Renderer>>>,
}
/// Everything a shown card was drawn from. When any part changes, the card is drawn again.
#[derive(Clone, PartialEq)]
struct CardWant {
    tab: TabId,
    slot: ApiRect,
    text: CardText,
    scale: f32,
    theme: Theme,
    contrast: Option<ContrastColors>,
}
/// A timer's message time has a grain of about 16 ms, so the delay gets this on top.
const MENU_TIMER_MARGIN_MS: u32 = 20;
const VK_ESCAPE_KEY: u16 = 0x1b;
const VK_LEFT_KEY: u16 = 0x25;
const VK_RIGHT_KEY: u16 = 0x27;
const VK_SPACE_KEY: u16 = 0x20;
const VK_F4_KEY: u16 = 0x73;

/// What the menu bar does when a menu goes away.
#[derive(Clone, Copy, PartialEq, Eq)]
enum MenuEnd {
    /// The bar lets go of the focus, and keys go to the text.
    Leave,
    /// Esc: the label keeps the focus.
    KeepBarFocus,
    /// The bar stays as it is: another menu opens, or the window is going away.
    Silent,
}

/// Wakes a window from any thread. The event handler gets `ShellEvent::Wake` on the
/// window's own thread. It uses a posted message, so nothing the window does with its
/// timers can replace it, and `SetTimer`'s rule about owning the window does not apply.
#[derive(Clone)]
pub struct ShellWaker {
    hwnd: Arc<AtomicIsize>,
    posted: Arc<AtomicBool>,
}
impl ShellWaker {
    #[doc(hidden)]
    pub fn test_target_is_cleared(&self) -> bool {
        self.hwnd.load(Ordering::Acquire) == 0
    }
    /// Returns false when the window has gone, or when Windows refused the message.
    /// A wake that is already on its way covers this one too.
    pub fn wake(&self) -> bool {
        let raw = self.hwnd.load(Ordering::Acquire);
        if raw == 0 {
            return false;
        }
        if self.posted.swap(true, Ordering::AcqRel) {
            return true;
        }
        // SAFETY: Windows checks the handle. The window clears it while it is destroyed.
        let sent = unsafe {
            PostMessageW(
                Some(HWND(raw as *mut c_void)),
                WM_SHELL_WAKE,
                WPARAM(0),
                LPARAM(0),
            )
        };
        if sent.is_err() {
            self.posted.store(false, Ordering::Release);
            return false;
        }
        true
    }
}

/// What the animation frames have cost, for a bench.
#[derive(Clone, Debug, Default)]
pub struct MotionStats {
    /// `ANIM_TIMER` wake-ups.
    pub ticks: u64,
    /// Frames painted with no text painter.
    pub frames: u64,
    /// How long each tick and its paint took, in microseconds. Kept for at most 100,000.
    pub frame_us: Vec<u32>,
}
type ContentPainter = Box<dyn FnMut(&mut DisplayList, ContentFrame)>;
type EventHandler = Box<dyn FnMut(&ShellHandle, ShellEvent)>;
struct Shared {
    clock: RefCell<Clock>,
    /// A test or a bench says motion runs, or does not, whatever the window's state is.
    motion_forced: Cell<Option<bool>>,
    /// Windows' "Animation effects" setting is off.
    animation_setting_off: Cell<bool>,
    anim_timer_on: Cell<bool>,
    /// For a test: where the cursor is, in client pixels. Windows sends a hidden window its
    /// leave notice at once, because the real cursor is never on it.
    test_cursor: Cell<Option<POINT>>,
    leave_by_test: Cell<bool>,
    fail_next_menu: Cell<bool>,
    motion_stats: RefCell<MotionStats>,
    message_hook: RefCell<Option<MessageHook>>,
    chord_filter: RefCell<Option<ChordFilter>>,
    /// What `ShellWaker` reads from other threads.
    waker: ShellWaker,
    hwnd: Cell<HWND>,
    dpi: Cell<u32>,
    fake_dpi: Option<u32>,
    record_commands: bool,
    tracking: Cell<Tracking>,
    fault: Option<TestFault>,
    monitor: Cell<isize>,
    /// The window took the count from `Rc::into_raw`. From then on, `WM_NCDESTROY` gives
    /// it back. A null handle cannot say this, because `WM_NCDESTROY` also clears it.
    adopted: Cell<bool>,
    top_margin: Cell<i32>,
    default_log: RefCell<Vec<u32>>,
    invalidated: RefCell<Vec<RECT>>,
    /// The buttons held since a press in the text area. While any is held, the text area
    /// holds the mouse: every move and release goes there, even over the row.
    content_buttons: Cell<u8>,
    high_surrogate: Cell<Option<u16>>,
    /// A key the strip or the key table used. Its `WM_CHAR` must not reach the content.
    /// A key the key table used. Its key-up must not reach the content either.
    swallow_up: Cell<Option<u16>>,
    /// The left button went down on this window and has not come up, as far as it knows.
    left_held: Cell<bool>,
    /// The owner is answering `OpenMenuGroup`, so the menu it opens belongs to the bar.
    answering_group: Cell<bool>,
    last_mouse: Cell<POINT>,
    ime_open: Cell<bool>,
    keys: RefCell<KeyTable>,
    painter: RefCell<Option<ContentPainter>>,
    state: RefCell<State>,
    handler: RefCell<Option<EventHandler>>,
    queue: RefCell<VecDeque<ShellEvent>>,
    problems: RefCell<Vec<ShellError>>,
    dispatching: Cell<bool>,
    /// The open menu. While `menu_active`, keys and mouse messages go to it and nowhere
    /// else: a key that also reached the bar would open the menu again.
    menu: RefCell<Option<MenuRun>>,
    menu_active: Cell<bool>,
    popup_renderers: RefCell<Option<PopupRendererFactory>>,
    /// The tab hover card on screen, the tab whose card waits for `CARD_TIMER`, and when
    /// the last card went.
    card: RefCell<Option<CardHost>>,
    card_waiting: Cell<Option<TabId>>,
    card_gone_at: Cell<f64>,
    /// The message being served is a key, so a menu it opens starts with a row selected.
    input_is_key: Cell<bool>,
    chosen_data: RefCell<Option<String>>,
}
impl Shared {
    fn report(&self, problem: ShellError) {
        {
            let mut problems = self.problems.borrow_mut();
            if problems.contains(&problem) {
                return;
            }
            if problems.len() < PROBLEM_LIMIT {
                problems.push(problem.clone());
            }
        }
        self.queue
            .borrow_mut()
            .push_back(ShellEvent::Problem(problem));
    }
    /// The only way to the state. `f` must not call anything that sends a message.
    fn with_state<R>(&self, message: u32, f: impl FnOnce(&mut State) -> R) -> Option<R> {
        match self.state.try_borrow_mut() {
            Ok(mut state) => Some(f(&mut state)),
            Err(_) => {
                self.report(ShellError::Reentered { message });
                None
            }
        }
    }
    fn scale(&self) -> f32 {
        self.dpi.get() as f32 / 96.0
    }
    fn dips(&self, px: POINT) -> Point {
        let s = self.scale();
        Point {
            x: Dip(px.x as f32 / s),
            y: Dip(px.y as f32 / s),
        }
    }
    fn screen_to_client(&self, mut at: POINT) -> POINT {
        unsafe {
            let _ = ScreenToClient(self.hwnd.get(), &mut at);
        }
        at
    }
    /// Asks for a repaint of only these rectangles.
    fn invalidate(&self, rects: &[ApiRect]) {
        let s = self.scale();
        let live: Vec<ApiRect> = rects
            .iter()
            .copied()
            .filter(|b| b.width.0 > 0.0 && b.height.0 > 0.0)
            .collect();
        if live.is_empty() {
            return;
        }
        let done = self.with_state(WM_PAINT, |state| {
            for b in &live {
                state.renderer.renderer().invalidate(*b);
            }
            state.needs_draw = true;
            state.needs_painter = true;
        });
        if done.is_none() {
            return;
        }
        for b in live {
            let rect = RECT {
                left: (b.x.0 * s).floor() as i32,
                top: (b.y.0 * s).floor() as i32,
                right: ((b.x.0 + b.width.0) * s).ceil() as i32,
                bottom: ((b.y.0 + b.height.0) * s).ceil() as i32,
            };
            let done = unsafe { InvalidateRect(Some(self.hwnd.get()), Some(&rect), false) };
            if self.record_commands && done.as_bool() {
                self.invalidated.borrow_mut().push(rect);
            }
        }
    }
    fn invalidate_all(&self) {
        let done = self.with_state(WM_PAINT, |state| {
            state.renderer.renderer().invalidate_all();
            state.needs_draw = true;
            state.needs_painter = true;
        });
        if done.is_some() {
            unsafe {
                let _ = InvalidateRect(Some(self.hwnd.get()), None, false);
            }
        }
    }
    fn apply(&self, requests: Vec<ViewRequest>, events: Vec<ShellEvent>) {
        let hwnd = self.hwnd.get();
        let mut rects = Vec::new();
        for request in requests {
            match request {
                ViewRequest::Invalidate(b) => rects.push(b),
                ViewRequest::CaptureMouse(true) => unsafe {
                    SetCapture(hwnd);
                },
                ViewRequest::CaptureMouse(false) => {
                    if let Err(e) = unsafe { ReleaseCapture() } {
                        self.report(win32("ReleaseCapture", e));
                    }
                }
                ViewRequest::SetFocus(id) if id != CONTENT_WIDGET => {
                    if let Err(e) = unsafe { SetFocus(Some(hwnd)) } {
                        self.report(win32("SetFocus", e));
                    }
                }
                // `FocusContent` tells the owner. The text area paints in this window.
                ViewRequest::SetFocus(_) => {}
                ViewRequest::Run(command) => self
                    .queue
                    .borrow_mut()
                    .push_back(ShellEvent::RunCommand(command)),
                ViewRequest::CancelComposition => self
                    .queue
                    .borrow_mut()
                    .push_back(ShellEvent::CancelComposition),
                ViewRequest::ContextMenu(at) => self
                    .queue
                    .borrow_mut()
                    .push_back(ShellEvent::ContextMenu(at)),
                ViewRequest::SetCursor(cursor) => {
                    self.with_state(WM_SETCURSOR, |state| state.content_cursor = cursor);
                }
                ViewRequest::RequestTimer(milliseconds) => {
                    let id =
                        unsafe { SetTimer(Some(hwnd), VIEW_TIMER as usize, milliseconds, None) };
                    if id == 0 {
                        self.report(win32("SetTimer", windows::core::Error::from_thread()));
                    }
                }
            }
        }
        self.invalidate(&rects);
        for event in events {
            if let ShellEvent::CaptionCommand(hit) = event {
                self.caption_command(hit);
            } else {
                self.queue.borrow_mut().push_back(event);
            }
        }
        self.sync_anim_timer();
    }
    /// One value says whether motion may run: not with the setting off, in high contrast,
    /// or in a window no one can see. A test can overrule it.
    fn motion_is_off(&self, contrast: bool) -> bool {
        if contrast || self.animation_setting_off.get() {
            return true;
        }
        match self.motion_forced.get() {
            Some(on) => !on,
            None => {
                let hwnd = self.hwnd.get();
                !unsafe { IsWindowVisible(hwnd) }.as_bool() || unsafe { IsIconic(hwnd) }.as_bool()
            }
        }
    }
    /// Tells the row, before a change, whether that change may move.
    fn refresh_motion(&self, state: &mut State, ctx: &mut ViewContext) {
        let off = self.motion_is_off(state.contrast.is_some());
        if state.strip.set_motion_off(off) {
            ctx.invalidate(state.strip.row_rect());
        }
    }
    /// The card the row wants now, if any. `Err` means the state is in use further up this
    /// call, so nothing can be known now and nothing changes.
    fn card_wanted(&self) -> Result<Option<CardWant>, ()> {
        let state = self.state.try_borrow().map_err(|_| ())?;
        // An open menu sits right under the row, and the card would cover it.
        if self.menu_active.get() {
            return Ok(None);
        }
        let Some((tab, slot)) = state.strip.card_target() else {
            return Ok(None);
        };
        let Some(index) = state.strip.index_of(tab) else {
            return Ok(None);
        };
        let shown = &state.strip.tabs()[index];
        Ok(Some(CardWant {
            tab,
            slot,
            text: CardText {
                title: shown.title.clone(),
                detail: shown.detail.clone(),
            },
            scale: self.scale(),
            theme: state.theme,
            contrast: state.contrast,
        }))
    }
    /// Shows, moves or hides the tab hover card to match the row. Chrome waits before the
    /// first card, and moves an open card to the next tab at once.
    fn sync_card(&self) {
        let Ok(shown) = self
            .card
            .try_borrow()
            .map(|card| card.as_ref().map(|c| c.want.clone()))
        else {
            return;
        };
        let Ok(wanted) = self.card_wanted() else {
            return;
        };
        let now = self.clock.borrow().now_ms();
        match wanted {
            None => {
                self.stop_card_wait();
                if shown.is_some() {
                    self.hide_card(now);
                }
            }
            Some(want) if shown.as_ref() == Some(&want) => {}
            Some(want) => {
                if shown.is_some() || now - self.card_gone_at.get() < CARD_QUICK_MS {
                    self.stop_card_wait();
                    self.show_card(want);
                } else if self.card_waiting.get() != Some(want.tab) {
                    let Ok(width) = self.state.try_borrow().map(|state| state.strip.tab_width())
                    else {
                        return;
                    };
                    let ms = card_delay_ms(width).round() as u32;
                    // SAFETY: the window is alive, and this runs on its thread.
                    let id_set =
                        unsafe { SetTimer(Some(self.hwnd.get()), CARD_TIMER as usize, ms, None) };
                    if id_set == 0 {
                        self.report(win32("SetTimer", windows::core::Error::from_thread()));
                        return;
                    }
                    self.card_waiting.set(Some(want.tab));
                }
            }
        }
    }
    fn stop_card_wait(&self) {
        if self.card_waiting.take().is_some() {
            // SAFETY: the window is alive, and this runs on its thread.
            if let Err(e) = unsafe { KillTimer(Some(self.hwnd.get()), CARD_TIMER as usize) } {
                self.report(win32("KillTimer", e));
            }
        }
    }
    fn on_card_timer(&self) {
        let waited = self.card_waiting.get();
        self.stop_card_wait();
        if let (Some(id), Ok(Some(want))) = (waited, self.card_wanted())
            && id == want.tab
        {
            self.show_card(want);
        }
    }
    fn hide_card(&self, now: f64) {
        // Dropping the card destroys its window, which sends messages: no borrow is held.
        let card = self.card.borrow_mut().take();
        drop(card);
        self.card_gone_at.set(now);
    }
    /// Draws a card for this tab and shows it under the tab, where Chrome's starts: at the
    /// tab's left edge, half the overlap before its slot, one row under the strip.
    fn show_card(&self, want: CardWant) {
        let old = self.card.borrow_mut().take();
        drop(old);
        let (slot, text, scale) = (want.slot, &want.text, want.scale);
        let drawn = self.with_state(WM_PAINT, |state| {
            let (width, height) = card_size(text, state.measurer.as_ref());
            let mut list = DisplayList::default();
            draw_card(
                &mut list,
                text,
                &state.theme,
                state.contrast,
                state.measurer.as_ref(),
                scale,
            );
            let row = state.strip.row_rect();
            (width, height, list, row.y.0 + row.height.0 + 1.0)
        });
        let Some((width, height, list, top)) = drawn else {
            return;
        };
        let size = (
            (width * scale).round().max(1.0) as u32,
            (height * scale).round().max(1.0) as u32,
        );
        let owner = self.hwnd.get();
        let mut at = POINT {
            x: ((slot.x.0 - 9.0) * scale).round() as i32,
            y: (top * scale).round() as i32,
        };
        // SAFETY: `at` is a valid point, and the window is alive.
        if !unsafe { ClientToScreen(owner, &mut at) }.as_bool() {
            self.report(win32("ClientToScreen", windows::core::Error::from_thread()));
            return;
        }
        let made = {
            let mut factory = self.popup_renderers.borrow_mut();
            match factory.as_mut() {
                Some(factory) => factory(size.0, size.1),
                None => {
                    self.report(ShellError::Menu(
                        "the owner has not called set_popup_renderers, so no hover card shows"
                            .into(),
                    ));
                    return;
                }
            }
        };
        let failed = renderer_error;
        let mut renderer = match made {
            Ok(renderer) => renderer,
            Err(error) => {
                self.report(failed("hover card renderer", error));
                return;
            }
        };
        if let Err(error) = renderer.set_dpi((scale * 96.0).round() as u32) {
            self.report(failed("hover card set_dpi", error));
            return;
        }
        let popup =
            match PopupWindow::create_passive(owner, at.x, at.y, size.0 as i32, size.1 as i32) {
                Ok(popup) => popup,
                Err(error) => {
                    self.report(win32("CreateWindowExW", error));
                    return;
                }
            };
        // Square corners and no dark frame are worth a report, not a missing card.
        if let Some(error) = popup.decoration_error() {
            self.report(win32("DwmSetWindowAttribute", error.clone()));
        }
        let renderer = Rc::new(RefCell::new(renderer));
        let painted = renderer.clone();
        popup.set_paint_handler(Box::new(move |dc, rect| {
            let Ok(mut renderer) = painted.try_borrow_mut() else {
                return;
            };
            if let Err(error) = renderer.present_rect(
                dc.0,
                PixelRect {
                    left: rect.left,
                    top: rect.top,
                    right: rect.right,
                    bottom: rect.bottom,
                },
            ) {
                eprintln!(
                    "copying a hover card to its window failed: {}",
                    error.message
                );
            }
        }));
        let drawn = popup.paint(renderer.borrow_mut().as_mut(), &list);
        if let Err(error) = drawn {
            self.report(failed("hover card draw", error));
            return;
        }
        // A hidden window's card stays hidden too, as its menus do.
        // SAFETY: a plain query on a live window.
        let on_screen = unsafe { IsWindowVisible(owner) }.as_bool();
        let shown = if on_screen {
            popup.show()
        } else {
            popup.begin_hidden()
        };
        if let Err(problem) = shown {
            self.report(ShellError::Menu(problem));
        }
        *self.card.borrow_mut() = Some(CardHost {
            popup,
            want,
            _renderer: renderer,
        });
    }
    /// The timer runs exactly while something moves.
    fn sync_anim_timer(&self) {
        self.sync_card();
        // A nested call has nothing to add: its caller comes back here.
        let Ok(state) = self.state.try_borrow() else {
            return;
        };
        let moving = state.strip.is_moving()
            || self
                .menu
                .try_borrow()
                .is_ok_and(|run| run.as_ref().is_some_and(MenuRun::is_revealing));
        drop(state);
        if moving == self.anim_timer_on.get() {
            return;
        }
        let hwnd = self.hwnd.get();
        if moving {
            let id = unsafe { SetTimer(Some(hwnd), ANIM_TIMER as usize, FRAME_MS, None) };
            if id == 0 {
                self.report(win32("SetTimer", windows::core::Error::from_thread()));
                self.finish_motion();
                return;
            }
        } else if let Err(e) = unsafe { KillTimer(Some(hwnd), ANIM_TIMER as usize) } {
            self.report(win32("KillTimer", e));
        }
        self.anim_timer_on.set(moving);
    }
    /// Repaints only these parts of the top row, with no text painter.
    fn invalidate_motion(&self, rects: &[ApiRect]) {
        let s = self.scale();
        let done = self.with_state(WM_PAINT, |state| {
            for b in rects {
                state.renderer.renderer().invalidate(*b);
            }
            state.needs_draw |= !rects.is_empty();
        });
        if done.is_none() {
            return;
        }
        for b in rects {
            let rect = RECT {
                left: (b.x.0 * s).floor() as i32,
                top: (b.y.0 * s).floor() as i32,
                right: ((b.x.0 + b.width.0) * s).ceil() as i32,
                bottom: ((b.y.0 + b.height.0) * s).ceil() as i32,
            };
            let done = unsafe { InvalidateRect(Some(self.hwnd.get()), Some(&rect), false) };
            if self.record_commands && done.as_bool() {
                self.invalidated.borrow_mut().push(rect);
            }
        }
    }
    /// One animation frame. Every value comes from the time that has gone by, so a late tick
    /// jumps to the right place. It touches no document.
    fn on_anim_timer(&self) {
        let began = std::time::Instant::now();
        let now = self.clock.borrow().now_ms();
        let rects = self.with_state(WM_TIMER, |state| state.strip.step_motion(now));
        let reveal = self.with_menu_out(|run| run.step_reveals(now));
        if let Some(Err(problem)) = reveal {
            self.report(ShellError::Menu(problem));
        }
        let rects = rects.unwrap_or_default();
        let hwnd = self.hwnd.get();
        self.invalidate_motion(&rects);
        self.sync_anim_timer();
        // A window that Windows does not paint, under a test or a bench that asked for motion.
        if !rects.is_empty()
            && self.motion_forced.get() == Some(true)
            && !unsafe { IsWindowVisible(hwnd) }.as_bool()
        {
            unsafe {
                SendMessageW(hwnd, WM_PAINT, Some(WPARAM(0)), Some(LPARAM(0)));
            }
        }
        let mut stats = self.motion_stats.borrow_mut();
        stats.ticks += 1;
        if stats.frame_us.len() < 100_000 {
            stats
                .frame_us
                .push(began.elapsed().as_micros().min(u128::from(u32::MAX)) as u32);
        }
    }
    /// Shows every end state at once: the window was hidden, minimized, moved to another DPI
    /// or is being closed, or a timer could not start.
    fn finish_motion(&self) {
        let (moved, row) = self
            .with_state(WM_TIMER, |state| {
                (state.strip.finish_motion(), state.strip.row_rect())
            })
            .unwrap_or((false, ApiRect::default()));
        if moved {
            self.invalidate(&[row]);
        }
        if let Some(Err(problem)) = self.with_menu_out(MenuRun::finish_reveals) {
            self.report(ShellError::Menu(problem));
        }
        self.sync_anim_timer();
    }
    /// Runs this with the open menu out of its slot, for work that sends messages: what those
    /// messages reach finds no menu and no borrow. A menu that ended meanwhile stays ended.
    fn with_menu_out<R>(&self, f: impl FnOnce(&mut MenuRun) -> R) -> Option<R> {
        let mut run = self.menu.try_borrow_mut().ok()?.take()?;
        let result = f(&mut run);
        let empty = self.menu.try_borrow().is_ok_and(|slot| slot.is_none());
        if self.menu_active.get() && empty {
            *self.menu.borrow_mut() = Some(run);
        } else {
            self.drop_menu_run(run);
            self.arm_leave_for_hold(self.hwnd.get());
        }
        Some(result)
    }
    fn read_animation_setting(&self) {
        match read_animation_off() {
            Ok(off) => self.animation_setting_off.set(off),
            Err(problem) => self.report(problem),
        }
    }
    /// Sets the row's flag after the system's settings changed. A motion under way ends.
    fn motion_settings_changed(&self) {
        let result = self.with_state(WM_SETTINGCHANGE, |state| {
            let mut ctx = ViewContext::default();
            self.refresh_motion(state, &mut ctx);
            ctx.requests
        });
        if let Some(requests) = result {
            self.apply(requests, Vec::new());
        }
        let contrast = self
            .with_state(WM_SETTINGCHANGE, |state| state.contrast.is_some())
            .unwrap_or(false);
        if self.motion_is_off(contrast) {
            self.finish_motion();
        }
    }
    /// True if the real cursor is still on this window, in the row's part that holds widths.
    /// A hidden window is never under the cursor.
    fn cursor_is_in_hold_zone(&self) -> bool {
        let at = match self.test_cursor.get() {
            Some(at) => at,
            None => {
                let mut at = POINT::default();
                if unsafe { GetCursorPos(&mut at) }.is_err()
                    || unsafe { WindowFromPoint(at) } != self.hwnd.get()
                {
                    return false;
                }
                self.screen_to_client(at)
            }
        };
        let at = self.dips(at);
        self.with_state(WM_MOUSELEAVE, |state| state.strip.in_hold_zone(at))
            .unwrap_or(false)
    }
    fn make_event(&self, kind: InputKind) -> InputEvent {
        InputEvent {
            time_us: u64::from(unsafe { GetMessageTime() } as u32) * 1000,
            kind,
        }
    }
    fn to_content(&self, kind: InputKind) {
        let event = self.make_event(kind);
        self.queue
            .borrow_mut()
            .push_back(ShellEvent::ContentInput(event));
    }
    /// Who holds the mouse decides. A press in the text area keeps every later move and
    /// release there, with capture, so that a selection drag can cross the row.
    fn mouse_button(&self, message: u32, button: MouseButton, at: Point, down: bool) {
        let bit = button_bit(button);
        let held = self.content_buttons.get();
        let modifiers = modifiers();
        if down {
            let kind = InputKind::MouseDown {
                at,
                button,
                modifiers,
            };
            if held != 0 {
                self.content_buttons.set(held | bit);
                self.to_content(kind);
                return;
            }
            let (handled, event) = self.input(message, kind);
            if handled == Handled::No {
                self.content_buttons.set(bit);
                unsafe {
                    SetCapture(self.hwnd.get());
                }
                self.queue
                    .borrow_mut()
                    .push_back(ShellEvent::ContentInput(event));
            }
            return;
        }
        let kind = InputKind::MouseUp {
            at,
            button,
            modifiers,
        };
        if held & bit != 0 {
            self.content_buttons.set(held & !bit);
            if held & !bit == 0
                && let Err(e) = unsafe { ReleaseCapture() }
            {
                self.report(win32("ReleaseCapture", e));
            }
            self.to_content(kind);
        } else {
            self.content_input(message, kind);
        }
    }
    fn input(&self, message: u32, kind: InputKind) -> (Handled, InputEvent) {
        let event = self.make_event(kind);
        let result = self.with_state(message, |state| {
            let mut ctx = ViewContext::default();
            let was_focused = state.menu_bar.focused().is_some();
            let is_mouse = matches!(
                event.kind,
                InputKind::MouseMove { .. }
                    | InputKind::MouseDown { .. }
                    | InputKind::MouseUp { .. }
                    | InputKind::Wheel { .. }
            );
            // Keys never come here. A key reads no motion state and no clock.
            if is_mouse {
                self.refresh_motion(state, &mut ctx);
            }
            // A press that began on the row keeps every mouse event until it ends.
            let handled = if is_mouse && state.strip.holds_mouse() {
                match state.strip.handle(&event, &mut ctx) {
                    Handled::Yes => Handled::Yes,
                    Handled::No => state.menu_bar.handle(&event, &mut ctx),
                }
            } else {
                match state.menu_bar.handle(&event, &mut ctx) {
                    Handled::Yes => {
                        // The pointer is on the bar now, so nothing on the row is under it.
                        if matches!(event.kind, InputKind::MouseMove { .. }) {
                            state.strip.pointer_left(&mut ctx);
                            state.strip.forget_tab_visit(&mut ctx);
                        }
                        Handled::Yes
                    }
                    Handled::No => state.strip.handle(&event, &mut ctx),
                }
            };
            let mut events = state.strip.take_events();
            bar_results(state, was_focused, &mut ctx, &mut events);
            (handled, ctx.requests, events)
        });
        let Some((handled, requests, events)) = result else {
            return (Handled::No, event);
        };
        self.apply(requests, events);
        (handled, event)
    }
    /// Sends input to the strip, and to the text area if the strip does not take it.
    fn content_input(&self, message: u32, kind: InputKind) {
        let (handled, event) = self.input(message, kind);
        if handled == Handled::No {
            self.queue
                .borrow_mut()
                .push_back(ShellEvent::ContentInput(event));
        }
    }
    fn strip_action(&self, message: u32, f: impl FnOnce(&mut TabStrip, &mut ViewContext)) {
        let result = self.with_state(message, |state| {
            let mut ctx = ViewContext::default();
            f(&mut state.strip, &mut ctx);
            (ctx.requests, state.strip.take_events())
        });
        if let Some((requests, events)) = result {
            self.apply(requests, events);
        }
    }
    /// A hold ends on the leave notice, so that one must be on its way. A press can use it up,
    /// and a close by mouse starts its hold after the press has ended.
    fn arm_leave_for_hold(&self, hwnd: HWND) {
        if self.tracking.get() != Tracking::None {
            return;
        }
        let held = self
            .state
            .try_borrow()
            .is_ok_and(|state| state.strip.width_is_held());
        if !held {
            return;
        }
        let mut at = POINT::default();
        match self.test_cursor.get() {
            Some(client) => {
                at = client;
                if !unsafe { ClientToScreen(hwnd, &mut at) }.as_bool() {
                    return;
                }
            }
            None => {
                if let Err(e) = unsafe { GetCursorPos(&mut at) } {
                    self.report(win32("GetCursorPos", e));
                    return;
                }
            }
        }
        let packed = (at.y as i16 as u16 as u32) << 16 | (at.x as i16 as u16 as u32);
        let code = self.on_nchittest(hwnd, WPARAM(0), LPARAM(packed as i32 as isize));
        self.track_leave(if code.0 as u32 == HTCLIENT {
            Tracking::Client
        } else {
            Tracking::NonClient
        });
    }
    fn track_leave(&self, wanted: Tracking) {
        if self.tracking.get() == wanted {
            return;
        }
        if self.leave_by_test.get() {
            self.tracking.set(wanted);
            return;
        }
        let mut flags = TME_LEAVE;
        if wanted == Tracking::NonClient {
            flags |= TME_NONCLIENT;
        }
        let mut track = TRACKMOUSEEVENT {
            cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
            dwFlags: flags,
            hwndTrack: self.hwnd.get(),
            dwHoverTime: 0,
        };
        match unsafe { TrackMouseEvent(&mut track) } {
            Ok(()) => self.tracking.set(wanted),
            Err(e) => self.report(win32("TrackMouseEvent", e)),
        }
    }
    fn system_command(&self, command: u32) {
        unsafe {
            SendMessageW(
                self.hwnd.get(),
                WM_SYSCOMMAND,
                Some(WPARAM(command as usize)),
                Some(LPARAM(0)),
            );
        }
    }
    fn frame_mode(&self, message: u32) -> Option<FrameMode> {
        self.with_state(message, |state| state.strip.frame_mode())
    }
    fn caption_command(&self, hit: CaptionHit) {
        match hit {
            CaptionHit::Minimize => self.system_command(SC_MINIMIZE),
            CaptionHit::Close => self.system_command(SC_CLOSE),
            CaptionHit::Maximize => match self.frame_mode(WM_SYSCOMMAND) {
                Some(FrameMode::FullScreen) => {
                    self.leave_full_screen();
                    if !unsafe { IsZoomed(self.hwnd.get()) }.as_bool() {
                        self.system_command(SC_MAXIMIZE);
                    }
                }
                Some(FrameMode::Maximized) => self.system_command(SC_RESTORE),
                Some(FrameMode::Restored) => self.system_command(SC_MAXIMIZE),
                None => {}
            },
            _ => {}
        }
    }
    fn toggle_full_screen(&self) {
        match self.frame_mode(WM_KEYDOWN) {
            Some(FrameMode::FullScreen) => self.leave_full_screen(),
            Some(_) => self.enter_full_screen(),
            None => {}
        }
    }
    fn enter_full_screen(&self) {
        let hwnd = self.hwnd.get();
        // Everything that can fail runs first, so that a failure changes nothing.
        let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
            self.report(ShellError::Win32 {
                call: "GetMonitorInfoW",
                message: "it returned false".into(),
            });
            return;
        }
        let mut placement = WINDOWPLACEMENT {
            length: size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        if let Err(e) = unsafe { GetWindowPlacement(hwnd, &mut placement) } {
            self.report(win32("GetWindowPlacement", e));
            return;
        }
        let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) };
        let was_maximized = unsafe { IsZoomed(hwnd) }.as_bool();
        let done = self.with_state(WM_KEYDOWN, |state| {
            state.saved = Some(SavedFrame {
                style,
                placement,
                was_maximized,
            });
            state.strip.set_frame_mode(FrameMode::FullScreen);
        });
        if done.is_none() {
            return;
        }
        let new_style =
            (style & !((WS_OVERLAPPEDWINDOW.0 | WS_MAXIMIZE.0) as isize)) | WS_POPUP.0 as isize;
        unsafe {
            SetWindowLongPtrW(hwnd, GWL_STYLE, new_style);
        }
        let b = info.rcMonitor;
        let moved = if self.fault == Some(TestFault::FullScreenMove) {
            Err(windows::core::Error::empty())
        } else {
            unsafe {
                SetWindowPos(
                    hwnd,
                    Some(HWND_TOP),
                    b.left,
                    b.top,
                    b.right - b.left,
                    b.bottom - b.top,
                    SWP_NOOWNERZORDER | SWP_FRAMECHANGED | SWP_NOACTIVATE,
                )
            }
        };
        if let Err(e) = moved {
            // The window did not move, so it must not stay styled as full screen.
            self.report(win32("SetWindowPos", e));
            unsafe {
                SetWindowLongPtrW(hwnd, GWL_STYLE, style);
            }
            self.with_state(WM_KEYDOWN, |state| {
                state.saved = None;
                state.strip.set_frame_mode(if was_maximized {
                    FrameMode::Maximized
                } else {
                    FrameMode::Restored
                });
            });
            return;
        }
        self.apply_frame();
        self.on_size(true);
    }
    fn leave_full_screen(&self) {
        let hwnd = self.hwnd.get();
        let saved = self.with_state(WM_KEYDOWN, |state| {
            let saved = state.saved.take();
            if let Some(saved) = &saved {
                state.strip.set_frame_mode(if saved.was_maximized {
                    FrameMode::Maximized
                } else {
                    FrameMode::Restored
                });
            }
            saved
        });
        let Some(Some(saved)) = saved else {
            return;
        };
        let visible = unsafe { IsWindowVisible(hwnd) }.as_bool();
        let plain = saved.style & !(WS_MAXIMIZE.0 as isize);
        let mut placement = saved.placement;
        if !visible {
            // A placement's show command would show a hidden window.
            placement.showCmd = SW_HIDE.0 as u32;
        }
        unsafe {
            SetWindowLongPtrW(hwnd, GWL_STYLE, plain);
        }
        if let Err(e) = unsafe { SetWindowPlacement(hwnd, &placement) } {
            self.report(win32("SetWindowPlacement", e));
        }
        if !visible && saved.was_maximized {
            unsafe {
                SetWindowLongPtrW(hwnd, GWL_STYLE, saved.style);
            }
        }
        if let Err(e) = unsafe {
            SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_FRAMECHANGED,
            )
        } {
            self.report(win32("SetWindowPos", e));
        }
        self.apply_frame();
        self.on_size(true);
    }
    /// Sets the dark frame, the corners and the 1-pixel frame extension.
    fn apply_frame(&self) {
        let hwnd = self.hwnd.get();
        let Some((dark, mode)) =
            self.with_state(WM_THEMECHANGED, |s| (s.dark, s.strip.frame_mode()))
        else {
            return;
        };
        let enabled = BOOL::from(dark);
        let corners = if mode == FrameMode::FullScreen {
            DWMWCP_DONOTROUND
        } else {
            DWMWCP_ROUND
        };
        // Terminal's `_UpdateFrameMargins`: the whole top of the frame, because a margin of
        // only the 1-pixel border has a transparency bug when the window is inactive.
        // Our opaque pixels then hide all of it except the row that `on_paint` paints black.
        let mut top = 0;
        if top_border_height(mode) != 0 {
            let mut frame = RECT::default();
            match unsafe {
                AdjustWindowRectExForDpi(
                    &mut frame,
                    WS_OVERLAPPEDWINDOW,
                    false,
                    WINDOW_EX_STYLE(0),
                    self.dpi.get(),
                )
            } {
                Ok(()) => top = -frame.top,
                Err(e) => self.report(win32("AdjustWindowRectExForDpi", e)),
            }
        }
        self.top_margin.set(top);
        let margins = MARGINS {
            cyTopHeight: top,
            ..Default::default()
        };
        unsafe {
            if let Err(e) = DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                (&enabled as *const BOOL).cast(),
                size_of::<BOOL>() as u32,
            ) {
                self.report(dwm("DwmSetWindowAttribute(dark)", e));
            }
            if let Err(e) = DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                (&corners as *const _ as *const c_void).cast(),
                size_of::<i32>() as u32,
            ) {
                self.report(dwm("DwmSetWindowAttribute(corners)", e));
            }
            if let Err(e) = DwmExtendFrameIntoClientArea(hwnd, &margins) {
                self.report(dwm("DwmExtendFrameIntoClientArea", e));
            }
        }
    }
    fn refresh_theme(&self) {
        let dark = read_dark().unwrap_or_else(|problem| {
            self.report(problem);
            false
        });
        let contrast = read_contrast().unwrap_or_else(|problem| {
            self.report(problem);
            None
        });
        self.apply_theme(dark, contrast);
    }
    fn apply_theme(&self, dark: bool, contrast: Option<ContrastColors>) {
        let theme = build_theme(dark, contrast);
        let changed = self.with_state(WM_THEMECHANGED, |state| {
            // `Theme` has no highlight text or gray text, so the colors compare too.
            let changed = state.dark != dark || state.theme != theme || state.contrast != contrast;
            state.dark = dark;
            state.theme = theme;
            state.contrast = contrast;
            state.strip.set_high_contrast(contrast);
            changed
        });
        self.motion_settings_changed();
        self.apply_frame();
        if changed == Some(true) {
            self.invalidate_all();
        }
        self.sync_card();
    }
    /// Matches the frame mode, renderer and layout to the client area. A minimized or
    /// empty window keeps what it has: the renderer refuses an empty bitmap.
    fn on_size(&self, force: bool) {
        let hwnd = self.hwnd.get();
        let mut client = RECT::default();
        if let Err(e) = unsafe { GetClientRect(hwnd, &mut client) } {
            self.report(win32("GetClientRect", e));
            return;
        }
        let (width, height) = (client.right - client.left, client.bottom - client.top);
        if width <= 0 || height <= 0 {
            return;
        }
        let zoomed = unsafe { IsZoomed(hwnd) }.as_bool();
        let scale = self.scale();
        let result = self.with_state(WM_SIZE, |state| {
            let before = state.strip.frame_mode();
            if before != FrameMode::FullScreen {
                state.strip.set_frame_mode(if zoomed {
                    FrameMode::Maximized
                } else {
                    FrameMode::Restored
                });
            }
            let mode_changed = before != state.strip.frame_mode();
            let size = (width as u32, height as u32);
            let mut problem = None;
            let size_changed = size != state.size;
            if size_changed {
                match state.renderer.renderer().resize(size.0, size.1) {
                    Ok(()) => state.size = size,
                    Err(e) => problem = Some(renderer_error("resize", e)),
                }
            }
            let content_before = state.content_rect();
            state.client_dips = (width as f32 / scale, height as f32 / scale);
            state.strip.set_scale(scale);
            // Terminal places its whole island, tabs and window buttons alike, below the
            // 1-pixel top border when restored (`_UpdateIslandPosition`). Its -1 when
            // maximized works around a XAML click bug that this window does not have.
            let border = top_border_height(state.strip.frame_mode()) as f32 / scale;
            let row = ApiRect {
                x: Dip(0.0),
                y: Dip(border),
                width: Dip(state.client_dips.0),
                height: Dip(state.strip.row_height()),
            };
            state.strip.layout(row, state.measurer.as_ref());
            state.menu_bar.layout(
                ApiRect {
                    x: Dip(0.0),
                    y: Dip(row.y.0 + row.height.0),
                    width: row.width,
                    height: state.theme.menu_bar_height,
                },
                state.measurer.as_ref(),
            );
            let content = state.content_rect();
            let moved = content != content_before;
            (problem, mode_changed, size_changed, moved, content)
        });
        let Some((problem, mode_changed, size_changed, moved, content)) = result else {
            return;
        };
        if moved {
            self.to_content(InputKind::Resize {
                width: content.width,
                height: content.height,
            });
        }
        if let Some(problem) = problem {
            self.report(problem);
        }
        if mode_changed {
            self.apply_frame();
        }
        if force || mode_changed || size_changed {
            self.invalidate_all();
        }
    }
    fn on_nccalcsize(&self, hwnd: HWND, w: WPARAM, l: LPARAM) -> LRESULT {
        // Both forms start with the rectangle: the `RECT` itself when `w` is 0, and
        // `rgrc[0]` of `NCCALCSIZE_PARAMS` otherwise. Microsoft documents client-area output
        // for both, so both get the same answer. Terminal returns early for the first form.
        let first = l.0 as *mut RECT;
        let original_top = unsafe { (*first).top };
        let result = unsafe { DefWindowProcW(hwnd, WM_NCCALCSIZE, w, l) };
        if result.0 != 0 {
            return result;
        }
        let mut rect = unsafe { *first };
        rect.top = original_top;
        // This message comes before WM_SIZE, so the window's own state is the newest.
        // Full screen clears WS_MAXIMIZE, so that it never counts here.
        if unsafe { IsZoomed(hwnd) }.as_bool() {
            let dpi = self.dpi.get();
            rect.top += unsafe {
                maximized_insets(
                    GetSystemMetricsForDpi(SM_CYSIZEFRAME, dpi),
                    GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi),
                )
            };
            match autohide_edges(hwnd) {
                Ok(edges) => rect = apply_autohide(rect, edges),
                Err(problem) => self.report(problem),
            }
        }
        unsafe {
            *first = rect;
        }
        LRESULT(0)
    }
    fn on_nchittest(&self, hwnd: HWND, w: WPARAM, l: LPARAM) -> LRESULT {
        // The left, right and bottom of the frame are outside the client area.
        let outer = unsafe { DefWindowProcW(hwnd, WM_NCHITTEST, w, l) };
        if outer.0 != HTCLIENT as isize {
            return outer;
        }
        let client = self.screen_to_client(xy(l));
        let at = self.dips(client);
        // During a slide, the + drawn here takes the click, and not the empty row that will
        // be here. Otherwise a click on it would start a move of the window.
        let code = self.with_state(WM_NCHITTEST, |state| {
            hit_code(state.strip.drawn_hit_test(at), state.strip.frame_mode())
        });
        LRESULT(code.unwrap_or(HTCLIENT) as isize)
    }
    /// A monitor can have its own text settings. If they changed, the renderer has asked
    /// for a full repaint, and Windows must be told too.
    fn refresh_text_settings(&self, hwnd: HWND) {
        match self.with_state(WM_DISPLAYCHANGE, |s| s.renderer.refresh(hwnd.0)) {
            Some(Ok(true)) => {
                self.with_state(WM_DISPLAYCHANGE, |s| {
                    s.needs_draw = true;
                    s.needs_painter = true;
                });
                unsafe {
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            }
            Some(Err(e)) => self.report(renderer_error("refresh_text_settings", e)),
            Some(Ok(false)) | None => {}
        }
    }
    fn on_dpi_changed(&self, hwnd: HWND, w: WPARAM, l: LPARAM) {
        self.finish_motion();
        let dpi = (w.0 & 0xffff) as u32;
        self.dpi.set(dpi);
        if let Some(Err(e)) = self.with_state(WM_DPICHANGED, |s| s.renderer.renderer().set_dpi(dpi))
        {
            self.report(renderer_error("set_dpi", e));
        }
        self.to_content(InputKind::DpiChange { dpi });
        let b = unsafe { *(l.0 as *const RECT) };
        if let Err(e) = unsafe {
            SetWindowPos(
                hwnd,
                None,
                b.left,
                b.top,
                b.right - b.left,
                b.bottom - b.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            )
        } {
            self.report(win32("SetWindowPos", e));
        }
        self.on_size(true);
        // A card drawn at the old scale is drawn again at the new one.
        self.sync_card();
    }
    fn on_paint(&self, hwnd: HWND) {
        let mut paint = PAINTSTRUCT::default();
        let dc = unsafe { BeginPaint(hwnd, &mut paint) };
        let rect = PixelRect {
            left: paint.rcPaint.left,
            top: paint.rcPaint.top,
            right: paint.rcPaint.right,
            bottom: paint.rcPaint.bottom,
        };
        // The owner paints with no borrow held, so that its painter can send messages.
        let job = self.with_state(WM_PAINT, |state| {
            let mode = state.strip.frame_mode();
            if !state.needs_draw {
                return (None, mode);
            }
            state.needs_draw = false;
            let whole = std::mem::take(&mut state.needs_painter);
            let mut list = std::mem::take(&mut state.list);
            list.commands.clear();
            let frame = ContentFrame {
                rect: state.content_rect(),
                theme: state.theme,
            };
            (Some((list, frame, whole)), mode)
        });
        let Some((job, mode)) = job else {
            unsafe {
                let _ = EndPaint(hwnd, &paint);
            }
            return;
        };
        let list = job.map(|(mut list, frame, whole)| {
            // An animation frame has nothing to do with the text.
            if !whole {
                self.motion_stats.borrow_mut().frames += 1;
                return (list, false);
            }
            list.push(DrawCommand::FillRect {
                rect: frame.rect,
                color: frame.theme.text_background,
            });
            let painter = self.painter.borrow_mut().take();
            if let Some(mut painter) = painter {
                list.push(DrawCommand::PushClip(frame.rect));
                painter(&mut list, frame);
                list.push(DrawCommand::PopClip);
                let mut slot = self.painter.borrow_mut();
                if slot.is_none() {
                    *slot = Some(painter);
                }
            }
            (list, true)
        });
        let problems = self.with_state(WM_PAINT, |state| state.paint(list, dc.0, rect));
        for problem in problems.unwrap_or_default() {
            self.report(problem);
        }
        // Terminal's `_OnPaint`: black has alpha 0, so the top border from DWM shows here.
        let border = top_border_height(mode);
        if paint.rcPaint.top < border {
            let top = RECT {
                bottom: border,
                ..paint.rcPaint
            };
            unsafe {
                FillRect(dc, &top, HBRUSH(GetStockObject(BLACK_BRUSH).0));
            }
        }
        unsafe {
            let _ = EndPaint(hwnd, &paint);
        }
    }
    fn on_ime_composition(&self, hwnd: HWND, l: LPARAM) -> bool {
        let read = |context, kind: IME_COMPOSITION_STRING| -> Option<String> {
            let bytes = unsafe { ImmGetCompositionStringW(context, kind, None, 0) };
            let mut units = vec![0u16; usize::try_from(bytes).ok()? / 2];
            unsafe {
                ImmGetCompositionStringW(
                    context,
                    kind,
                    Some(units.as_mut_ptr().cast()),
                    bytes as u32,
                );
            }
            Some(String::from_utf16_lossy(&units))
        };
        let context = unsafe { ImmGetContext(hwnd) };
        if context.is_invalid() {
            return false;
        }
        let flags = l.0 as u32;
        let mut consumed = false;
        if flags & GCS_RESULTSTR.0 != 0
            && let Some(text) = read(context, GCS_RESULTSTR)
        {
            self.ime_open.set(false);
            self.to_content(InputKind::ImeEnd { text });
            consumed = true;
        } else if flags & GCS_COMPSTR.0 != 0
            && let Some(text) = read(context, GCS_COMPSTR)
        {
            let cursor = unsafe { ImmGetCompositionStringW(context, GCS_CURSORPOS, None, 0) };
            self.to_content(InputKind::ImeUpdate {
                text,
                cursor_utf16: usize::try_from(cursor).unwrap_or(0),
            });
        }
        unsafe {
            let _ = ImmReleaseContext(hwnd, context);
        }
        consumed
    }
    fn on_key_table(&self, vk: u16, repeat: bool) -> bool {
        let Some(action) = self.keys.borrow().action(vk, modifiers()) else {
            return false;
        };
        self.swallow_up.set(Some(vk));
        swallow_char(true);
        self.bar_action(|bar, ctx| {
            bar.cancel_alt();
            // A Ctrl chord goes back to the text, as every other Ctrl chord does.
            if modifiers().ctrl && bar.focused().is_some() {
                bar.leave(ctx);
            }
        });
        if !repeat {
            match action {
                ShellAction::NewTab => self.queue.borrow_mut().push_back(ShellEvent::NewTab),
                ShellAction::ToggleFullScreen => self.toggle_full_screen(),
            }
        }
        true
    }
    fn on_char(&self, unit: u16) {
        if SWALLOW_CHAR.take() {
            return;
        }
        // Keys that pass the bar let go of it first, so a character here was not for the text.
        if self.bar_has_focus() {
            return;
        }
        let high = self.high_surrogate.take();
        match unit {
            0xd800..=0xdbff => {
                if let Some(high) = high {
                    self.report(ShellError::LoneSurrogate { unit: high });
                }
                self.high_surrogate.set(Some(unit));
            }
            0xdc00..=0xdfff => match high {
                Some(high) => {
                    let code =
                        0x10000 + ((u32::from(high) - 0xd800) << 10) + (u32::from(unit) - 0xdc00);
                    if let Some(c) = char::from_u32(code) {
                        self.to_content(InputKind::Char(c));
                    }
                }
                None => self.report(ShellError::LoneSurrogate { unit }),
            },
            _ => {
                if let Some(high) = high {
                    self.report(ShellError::LoneSurrogate { unit: high });
                }
                if let Some(c) = char::from_u32(u32::from(unit)) {
                    self.to_content(InputKind::Char(c));
                }
            }
        }
    }
    /// Input for the bar alone, from a menu: a switch to another label, or leaving.
    fn bar_input(&self, kind: InputKind) {
        let event = self.make_event(kind);
        self.bar_action(|bar, ctx| {
            bar.handle(&event, ctx);
        });
    }
    fn bar_action(&self, f: impl FnOnce(&mut MenuBar, &mut ViewContext)) {
        let result = self.with_state(WM_KEYDOWN, |state| {
            let mut ctx = ViewContext::default();
            let was_focused = state.menu_bar.focused().is_some();
            f(&mut state.menu_bar, &mut ctx);
            let mut events = Vec::new();
            bar_results(state, was_focused, &mut ctx, &mut events);
            (ctx.requests, events)
        });
        if let Some((requests, events)) = result {
            self.apply(requests, events);
        }
    }
    /// The open menu's tree in client dips. Its own places are on the screen.
    fn menu_widgets(&self) -> Option<Widget> {
        let run = self.menu.try_borrow().ok()?;
        let mut tree = View::widgets(&run.as_ref()?.view)?;
        let mut origin = POINT::default();
        if unsafe { ClientToScreen(self.hwnd.get(), &mut origin) }.as_bool() {
            let scale = self.scale();
            shift_widgets(&mut tree, origin.x as f32 / scale, origin.y as f32 / scale);
        }
        Some(tree)
    }
    fn bar_has_focus(&self) -> bool {
        self.with_state(WM_KEYDOWN, |state| state.menu_bar.focused().is_some())
            .unwrap_or(false)
    }
    /// True when a new composition must not start in the text, because the keys belong to
    /// a menu or the bar. One that began earlier goes on, so that its text is never lost.
    fn ime_is_blocked(&self) -> bool {
        !self.ime_open.get() && (self.menu_active.get() || self.bar_has_focus())
    }
    /// Asks the input method to drop what it has. It says no when it has nothing, and the
    /// messages it sends stay out of the text either way, so its answer changes nothing.
    fn cancel_ime(&self, hwnd: HWND) {
        let context = unsafe { ImmGetContext(hwnd) };
        if !context.is_invalid() {
            unsafe {
                let _ = ImmNotifyIME(context, NI_COMPOSITIONSTR, CPS_CANCEL, 0);
                let _ = ImmReleaseContext(hwnd, context);
            }
        }
    }
    fn open_group(&self) -> Option<usize> {
        self.with_state(WM_KEYDOWN, |state| state.menu_bar.open())
            .flatten()
    }
    /// Opens a menu under `anchor`, in client dips, and returns at once. The menu runs on
    /// the window's normal message loop.
    fn open_menu(self: &Rc<Self>, model: MenuModel, anchor: ApiRect) -> Result<(), ShellError> {
        // Moving along the bar shows the next menu whole, with no second reveal.
        let moving_along = self.answering_group.get() && self.menu_active.get();
        // A switch between labels: the old menu goes, and the bar stays as it is. Any other
        // menu, such as a context menu, takes over from the bar.
        self.end_menu(MenuEnd::Silent);
        if !self.answering_group.get() {
            self.bar_action(|bar, ctx| bar.leave(ctx));
        }
        let opened = self.start_menu(model, anchor, moving_along);
        if let Err(problem) = &opened {
            self.end_menu(MenuEnd::Silent);
            self.pointer_back_from_menu();
            self.bar_action(|bar, ctx| bar.close_popup(ctx));
            self.report(problem.clone());
        }
        opened
    }
    fn start_menu(
        self: &Rc<Self>,
        model: MenuModel,
        anchor: ApiRect,
        moving_along: bool,
    ) -> Result<(), ShellError> {
        if self.fail_next_menu.take() {
            return Err(ShellError::Menu("a test made this menu fail".into()));
        }
        if self.popup_renderers.borrow().is_none() {
            return Err(ShellError::Menu(
                "the owner has not called set_popup_renderers".into(),
            ));
        }
        let owner = self.hwnd.get();
        let scale = self.scale();
        let mut screen = POINT {
            x: (anchor.x.0 * scale).round() as i32,
            y: (anchor.y.0 * scale).round() as i32,
        };
        if !unsafe { ClientToScreen(owner, &mut screen) }.as_bool() {
            return Err(ShellError::Win32 {
                call: "ClientToScreen",
                message: "it returned false".into(),
            });
        }
        let monitor = unsafe { MonitorFromWindow(owner, MONITOR_DEFAULTTONEAREST) };
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
            return Err(ShellError::Win32 {
                call: "GetMonitorInfoW",
                message: "it returned false".into(),
            });
        }
        let work = ApiRect {
            x: Dip(info.rcWork.left as f32 / scale),
            y: Dip(info.rcWork.top as f32 / scale),
            width: Dip((info.rcWork.right - info.rcWork.left) as f32 / scale),
            height: Dip((info.rcWork.bottom - info.rcWork.top) as f32 / scale),
        };
        let on_screen_anchor = ApiRect {
            x: Dip(screen.x as f32 / scale),
            y: Dip(screen.y as f32 / scale),
            width: anchor.width,
            height: anchor.height,
        };
        let name = self
            .open_group()
            .map_or("QuickEdit menu", |index| MENU_LABELS[index]);
        let mut view = MenuView::new(WidgetId(20_000), name, model);
        view.work_area = Some(work);
        self.with_state(WM_KEYDOWN, |state| {
            let size = view.model.preferred_size(state.measurer.as_ref());
            let bounds = place_popup(on_screen_anchor, size, work, false);
            view.layout(bounds, state.measurer.as_ref());
        })
        .ok_or(ShellError::Reentered { message: 0 })?;
        if self.input_is_key.get() {
            view.open_keyboard();
        } else if self.left_held.get() {
            view.opened_by_held_press();
        }
        let weak = Rc::downgrade(self);
        let messages: PopupMessages = Rc::new(move |hwnd, msg, w, l| {
            let shared = weak.upgrade()?;
            // A screen reader may ask a popup itself. The owner's tree holds the open menu.
            if msg == WM_GETOBJECT {
                let hook = shared.message_hook.borrow().clone();
                return hook.and_then(|hook| hook(hwnd, msg, w, l));
            }
            let answer = shared.menu_mouse(hwnd, msg, w, l);
            shared.dispatch();
            answer
        });
        // A hidden window's menu stays hidden too.
        let on_screen = unsafe { IsWindowVisible(owner) }.as_bool();
        let mut run = MenuRun::new(owner, scale, on_screen, view, messages);
        let contrast = self
            .with_state(WM_KEYDOWN, |state| state.contrast.is_some())
            .unwrap_or(false);
        if !self.motion_is_off(contrast) {
            run.windows.set_open_parts(
                if moving_along { 1.0 } else { BAR_MENU_START },
                SUBMENU_START,
            );
        }
        self.menu_active.set(true);
        self.sync_card();
        let now = self.clock.borrow().now_ms();
        let synced = run.sync(now);
        let made = run.root().is_some();
        *self.menu.borrow_mut() = Some(run);
        if let Err(problem) = synced {
            if !made {
                return Err(ShellError::Menu(problem));
            }
            // A capture or a foreground watch that Windows refused: the menu still shows.
            self.report(ShellError::Menu(problem));
        }
        self.paint_menu();
        self.sync_anim_timer();
        Ok(())
    }
    /// Draws the menu first, shows a new level after, and copies its rows in at once. The screen
    /// can still show one frame of the box before the rows. A cloak and a desktop shadow were tried,
    /// neither helped on the real screen, and that frame is accepted.
    /// A level shows even if drawing failed, and the error is reported.
    fn paint_menu(&self) {
        self.with_menu_out(|run| {
            let factory = self.popup_renderers.borrow_mut().take();
            if let Some(mut factory) = factory {
                let painted = self.with_state(WM_PAINT, |state| {
                    run.paint(&mut factory, &state.theme, state.measurer.as_ref())
                });
                *self.popup_renderers.borrow_mut() = Some(factory);
                if let Some(Err(problem)) = painted {
                    self.report(problem);
                }
            }
            let now = self.clock.borrow().now_ms();
            // No state is borrowed here: taking the mouse sends `WM_CAPTURECHANGED` to the owner.
            if let Err(problem) = run.show_new_levels(now) {
                self.report(ShellError::Menu(problem));
            }
        });
    }
    /// Destroys the popups, so that none outlives its menu, and tells the bar.
    fn end_menu(&self, how: MenuEnd) {
        let run = self.menu.borrow_mut().take();
        let was_open = self.menu_active.replace(false);
        if let Some(run) = run {
            self.drop_menu_run(run);
        }
        if was_open {
            match how {
                MenuEnd::Leave => self.bar_action(|bar, ctx| bar.leave(ctx)),
                MenuEnd::KeepBarFocus => self.bar_action(|bar, ctx| bar.close_popup(ctx)),
                MenuEnd::Silent => {}
            }
            if how != MenuEnd::Silent {
                self.pointer_back_from_menu();
            }
        }
        self.sync_anim_timer();
    }
    /// The popup held the mouse, so the row heard no moves and the leave notice is gone. The
    /// row learns where the pointer is now. A pointer still on it needs a new notice.
    fn pointer_back_from_menu(&self) {
        let stays = self.cursor_is_in_hold_zone();
        self.strip_action(WM_MOUSELEAVE, |strip, ctx| {
            strip.pointer_checked(stays, ctx)
        });
        self.arm_leave_for_hold(self.hwnd.get());
    }
    fn drop_menu_run(&self, mut run: MenuRun) {
        if run.timer_set
            && let Err(e) = unsafe { KillTimer(Some(self.hwnd.get()), MENU_TIMER as usize) }
        {
            self.report(win32("KillTimer", e));
        }
        run.view.closed = true;
        if let Err(problem) = run.windows.sync(&run.view) {
            self.report(ShellError::Menu(problem));
        }
        // The popup held the mouse, so the next move must ask for the leave notice again.
        self.tracking.set(Tracking::None);
    }
    /// Gives an event to the open menu, and acts on what the menu asked for. `end` says
    /// what the bar does if this event closes the menu with no command.
    fn menu_event(&self, kind: InputKind, end: MenuEnd) -> Handled {
        // A screen reader follows the selected row by this.
        self.queue
            .borrow_mut()
            .push_back(ShellEvent::WidgetsChanged);
        let Some(mut run) = self.menu.borrow_mut().take() else {
            return Handled::No;
        };
        let event = self.make_event(kind);
        let mut ctx = ViewContext::default();
        let handled = run.view.handle(&event, &mut ctx);
        let mut commands = Vec::new();
        let mut repaint = false;
        let mut timer = None;
        for request in ctx.requests {
            match request {
                ViewRequest::Run(command) => commands.push(command),
                ViewRequest::Invalidate(_) => repaint = true,
                ViewRequest::RequestTimer(ms) => timer = Some(ms),
                // The first popup already holds the mouse for every level.
                _ => {}
            }
        }
        if let Some(ms) = timer {
            self.set_menu_timer(&mut run, ms);
        }
        if run.view.closed {
            let data = run.view.take_chosen_data();
            self.drop_menu_run(run);
            self.end_menu(if commands.is_empty() {
                end
            } else {
                MenuEnd::Leave
            });
            if data.is_some() {
                *self.chosen_data.borrow_mut() = data;
            }
            self.queue
                .borrow_mut()
                .extend(commands.into_iter().map(ShellEvent::RunCommand));
            return handled;
        }
        let now = self.clock.borrow().now_ms();
        if let Err(problem) = run.sync(now) {
            self.report(ShellError::Menu(problem));
        }
        // A new level has nothing else to bring it to the screen.
        repaint |= run.has_unshown_level();
        *self.menu.borrow_mut() = Some(run);
        if repaint {
            self.paint_menu();
        }
        self.sync_anim_timer();
        handled
    }
    fn set_menu_timer(&self, run: &mut MenuRun, ms: u32) {
        let id = unsafe {
            SetTimer(
                Some(self.hwnd.get()),
                MENU_TIMER as usize,
                ms + MENU_TIMER_MARGIN_MS,
                None,
            )
        };
        if id == 0 {
            self.report(win32("SetTimer", windows::core::Error::from_thread()));
        } else {
            run.timer_set = true;
        }
    }
    fn on_menu_timer(&self) {
        if let Err(e) = unsafe { KillTimer(Some(self.hwnd.get()), MENU_TIMER as usize) } {
            self.report(win32("KillTimer", e));
        }
        let Some(mut run) = self.menu.borrow_mut().take() else {
            return;
        };
        run.timer_set = false;
        let now_us = u64::from(unsafe { GetMessageTime() } as u32) * 1000;
        let opened = run.view.tick(now_us).is_some();
        if opened {
            let now = self.clock.borrow().now_ms();
            if let Err(problem) = run.sync(now) {
                self.report(ShellError::Menu(problem));
            }
        } else if run.view.waiting_for_submenu() {
            self.set_menu_timer(&mut run, 0);
        }
        *self.menu.borrow_mut() = Some(run);
        if opened {
            self.paint_menu();
            self.sync_anim_timer();
        }
    }
    /// The popups can go before their notice arrives. Nothing queued behind that may reach
    /// a menu the user can no longer see.
    fn end_if_dismissed(&self) {
        let dismissed = self.menu_active.get()
            && self.menu.try_borrow().is_ok_and(|run| {
                run.as_ref()
                    .is_some_and(|r| r.windows.dismissed().is_some())
            });
        if dismissed {
            self.end_menu(MenuEnd::Leave);
        }
    }
    /// A key while a menu is open. It goes to the menu alone.
    fn menu_key_down(
        &self,
        msg: u32,
        w: WPARAM,
        l: LPARAM,
        default: impl FnOnce() -> LRESULT,
    ) -> LRESULT {
        let vk = w.0 as u16;
        let repeat = l.0 & (1 << 30) != 0;
        let mut key_mods = modifiers();
        // Bit 29 says Alt is down. F10 alone is a system key too, and it has no such bit.
        key_mods.alt |= msg == WM_SYSKEYDOWN && l.0 & (1 << 29) != 0;
        let alt_key = matches!(vk, 0x12 | 0xa4 | 0xa5);
        if !repeat && self.swallow_up.get() == Some(vk) {
            self.swallow_up.set(None);
        }
        swallow_char(true);
        // AltGr reaches Windows programs as Ctrl plus Alt, and it types into the menu.
        if key_mods.alt && !key_mods.ctrl && !alt_key {
            // These never reach the view, but Alt's release must not count as a tap.
            if let Some(run) = self.menu.borrow_mut().as_mut() {
                run.view.cancel_alt_tap();
            }
            if vk == VK_F4_KEY || vk == VK_SPACE_KEY {
                self.end_menu(MenuEnd::Leave);
                swallow_char(false);
                return default();
            }
            if let Some(index) = MenuBar::mnemonic_label(vk)
                && self.open_group() != Some(index)
            {
                self.bar_input(InputKind::KeyDown {
                    virtual_key: vk,
                    modifiers: key_mods,
                    repeat,
                });
            }
            return LRESULT(0);
        }
        if vk == VK_F10.0 && !key_mods.shift && !key_mods.ctrl {
            // A held F10 acts once.
            if repeat {
                return LRESULT(0);
            }
            if self.open_group().is_some() {
                self.end_menu(MenuEnd::Leave);
            } else {
                // From any other menu, the keyboard moves on to the bar.
                self.end_menu(MenuEnd::Silent);
                self.bar_action(|bar, ctx| bar.focus_first(ctx));
            }
            self.swallow_up.set(Some(vk));
            return LRESULT(0);
        }
        if (vk == VK_LEFT_KEY || vk == VK_RIGHT_KEY)
            && self.open_group().is_some()
            && self
                .menu
                .borrow()
                .as_ref()
                .is_some_and(|run| run.view.arrow_moves_to_next_menu(vk == VK_RIGHT_KEY))
        {
            self.bar_input(InputKind::KeyDown {
                virtual_key: vk,
                modifiers: Modifiers::default(),
                repeat: false,
            });
            return LRESULT(0);
        }
        let end = if vk == VK_ESCAPE_KEY {
            MenuEnd::KeepBarFocus
        } else {
            MenuEnd::Leave
        };
        let handled = self.menu_event(
            InputKind::KeyDown {
                virtual_key: vk,
                modifiers: key_mods,
                repeat,
            },
            end,
        );
        // The menu has no use for a letter's key down: its `WM_CHAR` is what counts. A held
        // letter is not typed again: the key that opened this menu must not run its row.
        swallow_char(handled == Handled::Yes || repeat);
        if !self.menu_active.get() {
            self.swallow_up.set(Some(vk));
        }
        LRESULT(0)
    }
    fn menu_key_up(&self, msg: u32, w: WPARAM) -> LRESULT {
        let vk = w.0 as u16;
        if self.swallow_up.get() == Some(vk) {
            self.swallow_up.set(None);
            return LRESULT(0);
        }
        let mut key_mods = modifiers();
        key_mods.alt |= msg == WM_SYSKEYUP;
        // A lone tap of Alt ends the menu here, and the bar lets go with it.
        self.menu_event(
            InputKind::KeyUp {
                virtual_key: vk,
                modifiers: key_mods,
            },
            MenuEnd::Leave,
        );
        LRESULT(0)
    }
    /// A mouse message from a popup, or from the window while a menu is open. Points are
    /// the menu's own dips: the screen's pixels over the scale.
    fn menu_mouse(&self, hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> Option<LRESULT> {
        self.input_is_key.set(false);
        if msg == WM_LBUTTONUP {
            self.left_held.set(false);
        }
        self.end_if_dismissed();
        if !self.menu_active.get() {
            return None;
        }
        let scale = self.scale();
        let at = if matches!(msg, WM_MOUSEWHEEL | WM_MOUSEHWHEEL) {
            let screen = xy(l);
            Point {
                x: Dip(screen.x as f32 / scale),
                y: Dip(screen.y as f32 / scale),
            }
        } else if matches!(msg, WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP) {
            self.menu.borrow().as_ref()?.windows.pointer_on(hwnd, l)?
        } else {
            return None;
        };
        let notches = f32::from((w.0 >> 16) as i16) / WHEEL_DELTA as f32;
        let kind = match msg {
            WM_MOUSEMOVE => {
                let on_a_level = self.menu.borrow().as_ref()?.view.levels().iter().any(|r| {
                    at.x.0 >= r.x.0
                        && at.x.0 < r.x.0 + r.width.0
                        && at.y.0 >= r.y.0
                        && at.y.0 < r.y.0 + r.height.0
                });
                // Over a menu, no label counts as under the pointer.
                let client = if on_a_level {
                    POINT { x: -1, y: -1 }
                } else {
                    self.screen_to_client(POINT {
                        x: (at.x.0 * scale).round() as i32,
                        y: (at.y.0 * scale).round() as i32,
                    })
                };
                self.bar_input(InputKind::MouseMove {
                    at: self.dips(client),
                });
                InputKind::MouseMove { at }
            }
            WM_LBUTTONDOWN => InputKind::MouseDown {
                at,
                button: MouseButton::Left,
                modifiers: modifiers(),
            },
            WM_LBUTTONUP => InputKind::MouseUp {
                at,
                button: MouseButton::Left,
                modifiers: modifiers(),
            },
            WM_MOUSEHWHEEL => InputKind::Wheel {
                at,
                delta_x: notches,
                delta_y: 0.0,
                modifiers: modifiers(),
            },
            _ => InputKind::Wheel {
                at,
                delta_x: 0.0,
                delta_y: notches,
                modifiers: modifiers(),
            },
        };
        self.menu_event(kind, MenuEnd::Leave);
        Some(LRESULT(0))
    }
    /// A popup went away on its own. Only the open menu's first popup counts: `Caller`
    /// comes from this window's own closing, and the menu it names has gone by now.
    fn on_popup_dismissed(&self, w: WPARAM, l: LPARAM) {
        let current = self
            .menu
            .borrow()
            .as_ref()
            .and_then(MenuRun::root)
            .is_some_and(|root| root.0 as usize == w.0);
        if current && l.0 != PopupDismissed::Caller as isize {
            self.end_menu(MenuEnd::Leave);
        }
    }
    fn on_message(&self, hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        let default = || {
            if self.record_commands {
                self.default_log.borrow_mut().push(msg);
            }
            unsafe { DefWindowProcW(hwnd, msg, w, l) }
        };
        match msg {
            WM_KEYDOWN | WM_SYSKEYDOWN => {
                self.input_is_key.set(true);
                // A key may reach only a menu. A later close is not the mouse's.
                if let Ok(mut state) = self.state.try_borrow_mut() {
                    state.strip.forget_pointer_close();
                    // Chrome puts its card away at a key.
                    state.strip.block_card();
                }
                self.sync_card();
            }
            WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP
            | WM_MBUTTONDOWN | WM_MBUTTONUP | WM_XBUTTONDOWN | WM_XBUTTONUP => {
                self.input_is_key.set(false);
            }
            _ => {}
        }
        match msg {
            WM_LBUTTONDOWN => self.left_held.set(true),
            WM_LBUTTONUP => self.left_held.set(false),
            _ => {}
        }
        // Some of these take paths that never reach the bar, such as a drag of the title.
        if matches!(
            msg,
            WM_LBUTTONDOWN
                | WM_RBUTTONDOWN
                | WM_MBUTTONDOWN
                | WM_XBUTTONDOWN
                | WM_NCLBUTTONDOWN
                | WM_NCRBUTTONDOWN
                | WM_NCMBUTTONDOWN
                | WM_NCXBUTTONDOWN
                | WM_MOUSEWHEEL
                | WM_MOUSEHWHEEL
        ) {
            self.with_state(msg, |state| state.menu_bar.cancel_alt());
        }
        self.end_if_dismissed();
        if self.menu_active.get() {
            match msg {
                WM_KEYDOWN | WM_SYSKEYDOWN => return self.menu_key_down(msg, w, l, default),
                WM_KEYUP | WM_SYSKEYUP => return self.menu_key_up(msg, w),
                WM_CHAR => {
                    if !SWALLOW_CHAR.take()
                        && let Some(c) = char::from_u32(w.0 as u32)
                    {
                        self.menu_event(InputKind::Char(c), MenuEnd::Leave);
                    }
                    return LRESULT(0);
                }
                WM_MOUSEMOVE | WM_MOUSEWHEEL | WM_MOUSEHWHEEL | WM_LBUTTONUP => {
                    self.menu_mouse(hwnd, msg, w, l);
                    return LRESULT(0);
                }
                // The popup holds the mouse, so a press here means it lost it.
                WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN => {
                    self.end_menu(MenuEnd::Leave);
                    return LRESULT(0);
                }
                WM_RBUTTONUP | WM_MBUTTONUP | WM_XBUTTONUP => return LRESULT(0),
                // The owner answers a close and must find no menu in the way. The others
                // leave a popup in the wrong place, or take away what its keys depend on.
                WM_CLOSE | WM_KILLFOCUS | WM_DPICHANGED | WM_DISPLAYCHANGE | WM_SIZE | WM_MOVE => {
                    self.end_menu(MenuEnd::Leave);
                }
                WM_DESTROY => self.end_menu(MenuEnd::Silent),
                _ => {}
            }
        }
        match msg {
            POPUP_DISMISSED_MESSAGE => {
                self.on_popup_dismissed(w, l);
                LRESULT(0)
            }
            WM_TIMER if w.0 as u32 == MENU_TIMER => {
                self.on_menu_timer();
                LRESULT(0)
            }
            WM_TIMER if w.0 as u32 == ANIM_TIMER => {
                self.on_anim_timer();
                LRESULT(0)
            }
            WM_TIMER if w.0 as u32 == CARD_TIMER => {
                self.on_card_timer();
                LRESULT(0)
            }
            WM_SHOWWINDOW => {
                if w.0 == 0 {
                    self.finish_motion();
                }
                default()
            }
            WM_NCCALCSIZE => self.on_nccalcsize(hwnd, w, l),
            WM_NCHITTEST => self.on_nchittest(hwnd, w, l),
            WM_CREATE if self.fault == Some(TestFault::FailWmCreate) => LRESULT(-1),
            WM_ERASEBKGND => LRESULT(1),
            WM_SIZE => {
                if w.0 as u32 == SIZE_MINIMIZED {
                    self.finish_motion();
                } else {
                    self.on_size(false);
                }
                LRESULT(0)
            }
            WM_SETTINGCHANGE | WM_THEMECHANGED => {
                if msg == WM_SETTINGCHANGE {
                    self.read_animation_setting();
                }
                self.refresh_theme();
                self.motion_settings_changed();
                if msg == WM_SETTINGCHANGE {
                    self.refresh_text_settings(hwnd);
                }
                LRESULT(0)
            }
            WM_DISPLAYCHANGE => {
                self.refresh_text_settings(hwnd);
                default()
            }
            WM_MOVE => {
                let now = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) }.0 as isize;
                let moved = self.monitor.replace(now) != now
                    || self.fault == Some(TestFault::MoveChangesMonitor);
                if moved {
                    self.refresh_text_settings(hwnd);
                }
                default()
            }
            WM_DPICHANGED => {
                self.on_dpi_changed(hwnd, w, l);
                self.refresh_text_settings(hwnd);
                LRESULT(0)
            }
            WM_MOUSEMOVE => {
                self.track_leave(Tracking::Client);
                self.last_mouse.set(xy(l));
                let at = self.dips(xy(l));
                if self.content_buttons.get() != 0 {
                    self.to_content(InputKind::MouseMove { at });
                } else {
                    self.content_input(msg, InputKind::MouseMove { at });
                }
                LRESULT(0)
            }
            WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN | WM_LBUTTONUP
            | WM_RBUTTONUP | WM_MBUTTONUP | WM_XBUTTONUP => {
                let button = match msg {
                    WM_LBUTTONDOWN | WM_LBUTTONUP => MouseButton::Left,
                    WM_RBUTTONDOWN | WM_RBUTTONUP => MouseButton::Right,
                    WM_MBUTTONDOWN | WM_MBUTTONUP => MouseButton::Middle,
                    _ if (w.0 >> 16) & 0xffff == 1 => MouseButton::X1,
                    _ => MouseButton::X2,
                };
                let down = matches!(
                    msg,
                    WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN
                );
                self.mouse_button(msg, button, self.dips(xy(l)), down);
                LRESULT(if matches!(msg, WM_XBUTTONDOWN | WM_XBUTTONUP) {
                    1
                } else {
                    0
                })
            }
            WM_SETCURSOR => {
                if (l.0 & 0xffff) as u32 != HTCLIENT {
                    return default();
                }
                let at = self.dips(self.last_mouse.get());
                let id = self.with_state(msg, |state| {
                    let b = state.content_rect();
                    if at.y.0 >= b.y.0 {
                        state.content_cursor
                    } else {
                        MouseCursor::Arrow
                    }
                });
                match unsafe { LoadCursorW(None, cursor_id(id.unwrap_or(MouseCursor::Arrow))) } {
                    Ok(cursor) => unsafe {
                        SetCursor(Some(cursor));
                    },
                    Err(e) => self.report(win32("LoadCursorW", e)),
                }
                LRESULT(1)
            }
            WM_SHELL_WAKE => {
                self.waker.posted.store(false, Ordering::Release);
                self.queue.borrow_mut().push_back(ShellEvent::Wake);
                LRESULT(0)
            }
            WM_TIMER => {
                let id = w.0 as u32;
                if id == VIEW_TIMER
                    && let Err(e) = unsafe { KillTimer(Some(hwnd), w.0) }
                {
                    self.report(win32("KillTimer", e));
                }
                self.queue.borrow_mut().push_back(ShellEvent::Timer(id));
                LRESULT(0)
            }
            WM_SYSCOMMAND if self.record_commands => {
                let command = (w.0 as u32) & 0xfff0;
                self.with_state(msg, |state| state.commands.push(command));
                LRESULT(0)
            }
            WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
                if let Ok(mut state) = self.state.try_borrow_mut() {
                    state.strip.block_card();
                }
                let at = self.dips(self.screen_to_client(xy(l)));
                let notches = f32::from((w.0 >> 16) as i16) / WHEEL_DELTA as f32;
                let (delta_x, delta_y) = if msg == WM_MOUSEWHEEL {
                    (0.0, notches)
                } else {
                    (notches, 0.0)
                };
                self.content_input(
                    msg,
                    InputKind::Wheel {
                        at,
                        delta_x,
                        delta_y,
                        modifiers: modifiers(),
                    },
                );
                LRESULT(0)
            }
            WM_NCMOUSEMOVE => {
                self.track_leave(Tracking::NonClient);
                let at = self.dips(self.screen_to_client(xy(l)));
                self.input(msg, InputKind::MouseMove { at });
                // Terminal lets this reach `DefWindowProc` for every hit code, window
                // buttons too (`NonClientIslandWindow.cpp`, the `WM_NCMOUSEMOVE` case and
                // the `DefWindowProc` at the end of its handler). The Snap flyout may
                // depend on it.
                if self.leave_by_test.get() {
                    // It starts a watch of its own, and that sends a notice at once on a hidden
                    // window. A test of the notices' order posts its own.
                    return LRESULT(0);
                }
                default()
            }
            WM_MOUSELEAVE | WM_NCMOUSELEAVE => {
                let ended = if msg == WM_MOUSELEAVE {
                    Tracking::Client
                } else {
                    Tracking::NonClient
                };
                let tracking = self.tracking.get();
                if tracking == ended {
                    self.tracking.set(Tracking::None);
                }
                // The old kind's notice, after a move that already asked for the other kind.
                // Windows sends it behind that move, so that it says nothing about where the
                // pointer is now, and the move has already set the hover. A real leave of the
                // window still comes, as the notice of the kind being tracked.
                if tracking != Tracking::None && tracking != ended {
                    if msg == WM_MOUSELEAVE {
                        self.queue
                            .borrow_mut()
                            .push_back(ShellEvent::ContentPointerLeft);
                    }
                    return default();
                }
                // From a tab to the empty row counts as leaving too. The widths stay held.
                let stays = self.cursor_is_in_hold_zone();
                self.strip_action(msg, |strip, ctx| {
                    if stays {
                        strip.pointer_moved_off(ctx);
                    } else {
                        strip.pointer_left(ctx);
                    }
                });
                self.bar_action(|bar, ctx| bar.pointer_left(ctx));
                self.queue
                    .borrow_mut()
                    .push_back(ShellEvent::ContentPointerLeft);
                // The same handler in Terminal: its `break` reaches `DefWindowProc`.
                default()
            }
            // A fast second click arrives as a double click. It presses the button too.
            WM_NCLBUTTONDOWN | WM_NCLBUTTONDBLCLK if is_caption_code(w.0) => {
                let at = self.dips(self.screen_to_client(xy(l)));
                self.input(
                    msg,
                    InputKind::MouseDown {
                        at,
                        button: MouseButton::Left,
                        modifiers: modifiers(),
                    },
                );
                LRESULT(0)
            }
            WM_NCLBUTTONUP => {
                let at = self.dips(self.screen_to_client(xy(l)));
                let (handled, _) = self.input(
                    msg,
                    InputKind::MouseUp {
                        at,
                        button: MouseButton::Left,
                        modifiers: modifiers(),
                    },
                );
                if handled == Handled::Yes || is_caption_code(w.0) {
                    LRESULT(0)
                } else {
                    default()
                }
            }
            // A tab answers `HTCLIENT`, so its middle click is `WM_MBUTTONDOWN` above.
            WM_NCMBUTTONDOWN | WM_NCMBUTTONUP | WM_NCMBUTTONDBLCLK if is_top_row_code(w.0) => {
                LRESULT(0)
            }
            WM_CAPTURECHANGED => {
                if l.0 != hwnd.0 as isize {
                    if self.content_buttons.take() != 0 {
                        self.queue
                            .borrow_mut()
                            .push_back(ShellEvent::ContentCaptureLost);
                    }
                    self.strip_action(msg, |strip, ctx| strip.capture_lost(ctx));
                    self.arm_leave_for_hold(hwnd);
                }
                LRESULT(0)
            }
            WM_KEYDOWN | WM_SYSKEYDOWN => {
                // A held key that closed a menu must not go on into the text. A new press
                // of that key means its release went elsewhere, such as to a dialog.
                if self.swallow_up.get() == Some(w.0 as u16) {
                    if l.0 & (1 << 30) != 0 {
                        swallow_char(true);
                        return LRESULT(0);
                    }
                    self.swallow_up.set(None);
                }
                // Bit 30 says that the key was already down: this is a repeat.
                if self.on_key_table(w.0 as u16, l.0 & (1 << 30) != 0) {
                    return LRESULT(0);
                }
                let mut key_mods = modifiers();
                // Bit 29 says Alt is down. F10 alone is a system key too, and it has no such bit.
                key_mods.alt |= msg == WM_SYSKEYDOWN && l.0 & (1 << 29) != 0;
                let (handled, event) = self.input(
                    msg,
                    InputKind::KeyDown {
                        virtual_key: w.0 as u16,
                        modifiers: key_mods,
                        repeat: l.0 & (1 << 30) != 0,
                    },
                );
                self.after_key(msg, w, handled, event, default)
            }
            WM_KEYUP | WM_SYSKEYUP => {
                if self.swallow_up.get() == Some(w.0 as u16) {
                    self.swallow_up.set(None);
                    return LRESULT(0);
                }
                let mut key_mods = modifiers();
                key_mods.alt |= msg == WM_SYSKEYUP;
                let (handled, event) = self.input(
                    msg,
                    InputKind::KeyUp {
                        virtual_key: w.0 as u16,
                        modifiers: key_mods,
                    },
                );
                self.after_key(msg, w, handled, event, default)
            }
            WM_CHAR => {
                self.on_char(w.0 as u16);
                LRESULT(0)
            }
            WM_SYSCHAR => {
                // Alt+Space opens the system menu. For any other Alt+letter, the default
                // handler looks for a menu, finds none and beeps.
                if w.0 == usize::from(b' ') {
                    default()
                } else {
                    LRESULT(0)
                }
            }
            WM_IME_STARTCOMPOSITION if self.ime_is_blocked() => {
                self.cancel_ime(hwnd);
                LRESULT(0)
            }
            WM_IME_COMPOSITION if self.ime_is_blocked() => LRESULT(0),
            WM_IME_STARTCOMPOSITION => {
                self.ime_open.set(true);
                self.to_content(InputKind::ImeStart);
                default()
            }
            WM_IME_COMPOSITION => {
                if self.on_ime_composition(hwnd, l) {
                    LRESULT(0)
                } else {
                    default()
                }
            }
            WM_IME_ENDCOMPOSITION => {
                if self.ime_open.take() {
                    self.to_content(InputKind::ImeEnd {
                        text: String::new(),
                    });
                }
                default()
            }
            WM_SETFOCUS | WM_KILLFOCUS => {
                let kind = if msg == WM_SETFOCUS {
                    InputKind::Focus
                } else {
                    InputKind::Blur
                };
                self.input(msg, kind.clone());
                self.to_content(kind);
                LRESULT(0)
            }
            WM_GETMINMAXINFO => {
                let info = l.0 as *mut MINMAXINFO;
                let t = ShellTokens::from_theme(&Theme::new(ThemeKind::Light));
                // The limits are for the client area, so the frame comes on top.
                let (mut outer, mut client) = (RECT::default(), RECT::default());
                unsafe {
                    let _ = GetWindowRect(hwnd, &mut outer);
                    let _ = GetClientRect(hwnd, &mut client);
                    (*info).ptMinTrackSize.x = (t.min_window_width * self.scale()).ceil() as i32
                        + (outer.right - outer.left)
                        - client.right;
                    (*info).ptMinTrackSize.y = (t.min_window_height * self.scale()).ceil() as i32
                        + (outer.bottom - outer.top)
                        - client.bottom;
                }
                LRESULT(0)
            }
            WM_PAINT => {
                self.on_paint(hwnd);
                LRESULT(0)
            }
            WM_CLOSE => {
                self.finish_motion();
                // The owner answers. Unsaved work may need a question first.
                self.queue
                    .borrow_mut()
                    .push_back(ShellEvent::CloseWindowRequested);
                LRESULT(0)
            }
            WM_DESTROY => {
                self.finish_motion();
                self.queue
                    .borrow_mut()
                    .push_back(ShellEvent::WindowDestroyed);
                LRESULT(0)
            }
            _ => default(),
        }
    }
    /// Every key the strip does not take reaches the owner, chords too. Alt alone and F10
    /// never reach `DefWindowProcW`, which would start the invisible menu loop. Other
    /// system keys, such as Alt+F4, must reach it.
    fn after_key(
        &self,
        msg: u32,
        w: WPARAM,
        handled: Handled,
        event: InputEvent,
        default: impl FnOnce() -> LRESULT,
    ) -> LRESULT {
        let down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
        if handled == Handled::Yes {
            if down {
                swallow_char(true);
            }
            return LRESULT(0);
        }
        if down {
            // A key that is a command has no character, so none reaches the text and an
            // input method never sees it. The owner still gets the key, below.
            let chord = match (&event.kind, self.chord_filter.borrow().as_ref()) {
                (
                    InputKind::KeyDown {
                        virtual_key,
                        modifiers,
                        ..
                    },
                    Some(filter),
                ) => filter(*virtual_key, *modifiers),
                _ => false,
            };
            swallow_char(chord);
        }
        self.queue
            .borrow_mut()
            .push_back(ShellEvent::ContentInput(event));
        let menu_key = w.0 == usize::from(VK_MENU.0) || w.0 == usize::from(VK_F10.0);
        if (msg == WM_SYSKEYDOWN || msg == WM_SYSKEYUP) && !menu_key {
            return default();
        }
        LRESULT(0)
    }
    /// Gives waiting events to the owner, with no borrow held. The handler may send
    /// messages or run a dialog: a nested call finds `dispatching` set and leaves its
    /// events for this loop.
    fn dispatch(self: &Rc<Self>) {
        if self.dispatching.get() {
            return;
        }
        let Some(mut handler) = self.handler.borrow_mut().take() else {
            return;
        };
        self.dispatching.set(true);
        let handle = ShellHandle {
            shared: Rc::downgrade(self),
        };
        loop {
            let event = self.queue.borrow_mut().pop_front();
            let Some(event) = event else {
                break;
            };
            self.answering_group
                .set(matches!(event, ShellEvent::OpenMenuGroup(..)));
            handler(&handle, event);
            self.answering_group.set(false);
        }
        self.dispatching.set(false);
        let mut slot = self.handler.borrow_mut();
        if slot.is_none() {
            *slot = Some(handler);
        }
    }
}

fn clear_focus(widget: &mut Widget) {
    widget.states.focused = false;
    widget.children.iter_mut().for_each(clear_focus);
}
/// Moves a tree from one place to another. A row out of view has an empty rectangle, and
/// it stays empty.
fn shift_widgets(widget: &mut Widget, dx: f32, dy: f32) {
    if widget.bounds != ApiRect::default() {
        widget.bounds.x.0 -= dx;
        widget.bounds.y.0 -= dy;
    }
    for child in &mut widget.children {
        shift_widgets(child, dx, dy);
    }
}

thread_local! {
    /// The key being handled needs no character. `run_message_loop` then skips translating
    /// it, so that no character exists to go astray, and an input method never sees the
    /// key. A loop that translates first still works: `on_char` reads this and eats one.
    static SWALLOW_CHAR: Cell<bool> = const { Cell::new(false) };
}
fn swallow_char(value: bool) {
    SWALLOW_CHAR.set(value);
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        if msg == WM_NCCREATE {
            let create = l.0 as *const CREATESTRUCTW;
            let raw = (*create).lpCreateParams as *const Shared;
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, raw as isize);
            (*raw).adopted.set(true);
            (*raw).hwnd.set(hwnd);
            (*raw).waker.hwnd.store(hwnd.0 as isize, Ordering::Release);
            let dpi = (*raw).fake_dpi.unwrap_or_else(|| GetDpiForWindow(hwnd));
            (*raw).dpi.set(dpi);
            if let Some(()) = (*raw).with_state(msg, |s| s.strip.set_scale(dpi as f32 / 96.0)) {}
            // The DPI is set before anything can draw.
            if let Some(Err(e)) = (*raw).with_state(msg, |s| s.renderer.renderer().set_dpi(dpi)) {
                (*raw).report(renderer_error("set_dpi", e));
            }
            return DefWindowProcW(hwnd, msg, w, l);
        }
        let raw = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Shared;
        if raw.is_null() {
            return DefWindowProcW(hwnd, msg, w, l);
        }
        // This count keeps the state alive even if the handler destroys the window.
        Rc::increment_strong_count(raw);
        let shared = Rc::from_raw(raw);
        if msg == WM_NCDESTROY {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            shared.waker.hwnd.store(0, Ordering::Release);
            shared.hwnd.set(HWND::default());
            // This drop ends the count that GWLP_USERDATA held.
            drop(Rc::from_raw(raw));
            return DefWindowProcW(hwnd, msg, w, l);
        }
        // The owner's hook goes first, with no borrow held. It holds its own `Rc`, so that it can
        // destroy the window inside this call.
        let hook = shared.message_hook.borrow().clone();
        if let Some(hook) = hook
            && let Some(answer) = hook(hwnd, msg, w, l)
        {
            shared.dispatch();
            return answer;
        }
        let result = shared.on_message(hwnd, msg, w, l);
        // The owner's handler may run a nested loop. This key's own answer still counts.
        let swallow = SWALLOW_CHAR.get();
        shared.dispatch();
        SWALLOW_CHAR.set(swallow);
        result
    }
}

/// A way to reach a window from an event handler or an owner. It keeps nothing alive,
/// and after the window is gone its calls return `ShellError::WindowGone`.
#[derive(Clone)]
pub struct ShellHandle {
    shared: Weak<Shared>,
}
/// Sees each message before the window does. `Some` is the answer, and the window never sees
/// that message. The hook runs with no borrow of the window held.
pub type MessageHook = Rc<dyn Fn(HWND, u32, WPARAM, LPARAM) -> Option<LRESULT>>;
/// Says whether a key press is a command, and so has no character.
pub type ChordFilter = Box<dyn Fn(u16, Modifiers) -> bool>;
impl ShellHandle {
    fn live(&self) -> Result<Rc<Shared>, ShellError> {
        let shared = self.shared.upgrade().ok_or(ShellError::WindowGone)?;
        if shared.hwnd.get().is_invalid() {
            return Err(ShellError::WindowGone);
        }
        Ok(shared)
    }
    pub fn hwnd(&self) -> Result<*mut c_void, ShellError> {
        Ok(self.live()?.hwnd.get().0)
    }
    /// A way for any thread to wake this window. It stays safe to use after the window
    /// has gone.
    pub fn waker(&self) -> Result<ShellWaker, ShellError> {
        Ok(self.live()?.waker.clone())
    }
    /// Reads or changes the strip, then repaints the row. The closure must not run a
    /// dialog or a message loop: messages sent meanwhile take the default path and
    /// report `ShellError::Reentered`.
    pub fn with_strip<R>(&self, f: impl FnOnce(&mut TabStrip) -> R) -> Result<R, ShellError> {
        let shared = self.live()?;
        let (result, row, events, release) = {
            let mut state = shared
                .state
                .try_borrow_mut()
                .map_err(|_| ShellError::Reentered { message: 0 })?;
            let off = shared.motion_is_off(state.contrast.is_some());
            state.strip.set_motion_off(off);
            let result = f(&mut state.strip);
            (
                result,
                state.strip.row_rect(),
                state.strip.take_events(),
                state.strip.take_capture_release(),
            )
        };
        let mut requests = vec![ViewRequest::Invalidate(row)];
        if release {
            requests.push(ViewRequest::CaptureMouse(false));
        }
        shared.apply(requests, events);
        shared.dispatch();
        shared.arm_leave_for_hold(shared.hwnd.get());
        Ok(result)
    }
    /// For a test or a bench: `Some(true)` runs motion even in a hidden window, and
    /// `Some(false)` stops it. `None` goes back to what the window's state says.
    #[doc(hidden)]
    pub fn force_motion(&self, on: Option<bool>) -> Result<(), ShellError> {
        let shared = self.live()?;
        shared.motion_forced.set(on);
        shared.motion_settings_changed();
        Ok(())
    }
    /// For a test: takes the place of Windows' setting until the next `WM_SETTINGCHANGE`.
    #[doc(hidden)]
    pub fn set_animation_setting_off(&self, off: bool) -> Result<(), ShellError> {
        let shared = self.live()?;
        shared.animation_setting_off.set(off);
        shared.motion_settings_changed();
        Ok(())
    }
    /// For a test: where the leave notice finds the cursor, in client pixels.
    #[doc(hidden)]
    pub fn set_test_cursor(&self, at: Option<(i32, i32)>) -> Result<(), ShellError> {
        self.live()?
            .test_cursor
            .set(at.map(|(x, y)| POINT { x, y }));
        Ok(())
    }
    /// For a test: Windows sends no leave notice, and only the test's own posted ones arrive.
    /// A hidden window otherwise gets one at once, as no cursor is ever on it, and that hides
    /// the order of a person's pointer.
    #[doc(hidden)]
    pub fn set_leave_by_test(&self, on: bool) -> Result<(), ShellError> {
        self.live()?.leave_by_test.set(on);
        Ok(())
    }
    /// For a test: the next new menu fails to start.
    #[doc(hidden)]
    pub fn fail_next_menu(&self) -> Result<(), ShellError> {
        self.live()?.fail_next_menu.set(true);
        Ok(())
    }
    /// For a test: the kind of leave notice on its way.
    #[doc(hidden)]
    pub fn leave_notice_armed(&self) -> Result<&'static str, ShellError> {
        Ok(match self.live()?.tracking.get() {
            Tracking::None => "none",
            Tracking::Client => "client",
            Tracking::NonClient => "non-client",
        })
    }
    /// For a test: what happened to the open menu's levels, in order.
    #[doc(hidden)]
    pub fn menu_steps(&self) -> Result<Vec<MenuStep>, ShellError> {
        let shared = self.live()?;
        let run = shared.menu.borrow();
        Ok(run.as_ref().map_or(Vec::new(), |run| run.steps().to_vec()))
    }
    /// For a test: motion reads this clock, in the row and in menus.
    #[doc(hidden)]
    pub fn set_motion_clock(&self, clock: Clock) -> Result<(), ShellError> {
        let shared = self.live()?;
        *shared.clock.borrow_mut() = clock.clone();
        shared.with_state(WM_TIMER, |state| state.strip.set_motion_clock(clock));
        Ok(())
    }
    /// For a test: the tab whose hover card is up, and what it says.
    #[doc(hidden)]
    pub fn hover_card(&self) -> Result<Option<(TabId, CardText)>, ShellError> {
        let shared = self.live()?;
        let card = shared.card.borrow();
        Ok(card.as_ref().map(|c| (c.want.tab, c.want.text.clone())))
    }
    /// For a test: the tab whose card waits for its timer.
    #[doc(hidden)]
    pub fn hover_card_waiting(&self) -> Result<Option<TabId>, ShellError> {
        Ok(self.live()?.card_waiting.get())
    }
    /// For a test: what the window does when the card's wait ends.
    #[doc(hidden)]
    pub fn hover_card_tick(&self) -> Result<(), ShellError> {
        self.live()?.on_card_timer();
        Ok(())
    }
    /// For a test: the card window's place on the screen.
    #[doc(hidden)]
    pub fn hover_card_bounds(&self) -> Result<Option<RECT>, ShellError> {
        let shared = self.live()?;
        let card = shared.card.borrow();
        Ok(card.as_ref().and_then(|c| c.popup.bounds().ok()))
    }
    /// For a test: what the window would do on the next `ANIM_TIMER`.
    #[doc(hidden)]
    pub fn motion_tick(&self) -> Result<(), ShellError> {
        let shared = self.live()?;
        shared.on_anim_timer();
        Ok(())
    }
    /// True while the window's animation timer runs.
    pub fn motion_timer_running(&self) -> Result<bool, ShellError> {
        Ok(self.live()?.anim_timer_on.get())
    }
    /// Shows every end state at once.
    pub fn finish_motion(&self) -> Result<(), ShellError> {
        self.live()?.finish_motion();
        Ok(())
    }
    /// What the animation frames have cost so far.
    pub fn motion_stats(&self) -> Result<MotionStats, ShellError> {
        Ok(self.live()?.motion_stats.borrow().clone())
    }
    pub fn add_tab(&self, tab: Tab) -> Result<TabId, ShellError> {
        self.with_strip(|strip| strip.add_tab(tab))
    }
    /// Removes a tab, as the answer to `CloseTabRequested`. An id that has already gone
    /// does nothing.
    pub fn close_tab(&self, id: TabId) -> Result<(), ShellError> {
        self.with_strip(|strip| strip.close(id))
    }
    /// The text area in dips: the client area under the row.
    pub fn content_rect(&self) -> Result<ApiRect, ShellError> {
        let shared = self.live()?;
        let state = shared
            .state
            .try_borrow()
            .map_err(|_| ShellError::Reentered { message: 0 })?;
        Ok(state.content_rect())
    }
    pub fn theme(&self) -> Result<Theme, ShellError> {
        let shared = self.live()?;
        let state = shared
            .state
            .try_borrow()
            .map_err(|_| ShellError::Reentered { message: 0 })?;
        Ok(state.theme)
    }
    /// The top row, the menu bar and any open menu, for the screen reader provider. An open
    /// bar menu lies under its label, and any other menu under this tree's root. Every
    /// place is in client dips, and at most one widget says it has the focus.
    pub fn widgets(&self) -> Result<Widget, ShellError> {
        let shared = self.live()?;
        let popup = shared.menu_widgets();
        let state = shared
            .state
            .try_borrow()
            .map_err(|_| ShellError::Reentered { message: 0 })?;
        let mut children = Vec::with_capacity(3);
        if let Some(mut strip) = state.strip.widgets() {
            if popup.is_some() {
                clear_focus(&mut strip);
            }
            children.push(strip);
        }
        let mut bar = state.menu_bar.widgets();
        match (popup, state.menu_bar.open()) {
            (Some(menu), Some(open)) => bar.children[open].children.push(menu),
            (Some(menu), None) => children.push(menu),
            (None, _) => {}
        }
        children.push(bar);
        Ok(Widget {
            char_boxes: Vec::new(),
            access_key: None,
            id: WidgetId(9_999),
            bounds: ApiRect {
                x: Dip(0.0),
                y: Dip(0.0),
                width: Dip(state.client_dips.0),
                height: Dip(state.content_rect().y.0),
            },
            role: WidgetRole::Group,
            name: "Window controls".into(),
            value: None,
            states: WidgetStates {
                enabled: true,
                ..Default::default()
            },
            selection: None,
            range_value: None,
            description: None,
            children,
        })
    }
    /// Sets the hook that sees each message first. UI Automation, drops and activation use it.
    pub fn set_message_hook(&self, hook: MessageHook) -> Result<(), ShellError> {
        *self.live()?.message_hook.borrow_mut() = Some(hook);
        Ok(())
    }
    /// Sets the check that says a key press is a command, so that it makes no character.
    pub fn set_chord_filter(&self, filter: ChordFilter) -> Result<(), ShellError> {
        *self.live()?.chord_filter.borrow_mut() = Some(filter);
        Ok(())
    }
    /// A screen reader's Invoke on a painted control of the top row, the bar or an open menu.
    /// False means this window has no such control. No borrow is held while it acts.
    pub fn invoke_widget(&self, id: WidgetId) -> Result<bool, ShellError> {
        let shared = self.live()?;
        // An open menu's rows first.
        if shared.menu.borrow().is_some() {
            let mut ctx = ViewContext::default();
            let found = shared
                .menu
                .borrow_mut()
                .as_mut()
                .is_some_and(|run| run.view.invoke_row(id, &mut ctx));
            if found {
                let commands: Vec<CommandId> = ctx
                    .requests
                    .iter()
                    .filter_map(|request| match request {
                        ViewRequest::Run(command) => Some(*command),
                        _ => None,
                    })
                    .collect();
                if !commands.is_empty() {
                    let data = shared
                        .menu
                        .borrow_mut()
                        .as_mut()
                        .and_then(|run| run.view.take_chosen_data());
                    shared.end_menu(MenuEnd::Leave);
                    *shared.chosen_data.borrow_mut() = data;
                    for command in commands {
                        shared
                            .queue
                            .borrow_mut()
                            .push_back(ShellEvent::RunCommand(command));
                    }
                } else {
                    shared.paint_menu();
                }
                shared.dispatch();
                return Ok(true);
            }
        }
        let bar_base = 10_000_u64;
        if let Some(index) = id.0.checked_sub(bar_base + 1)
            && (index as usize) < qe_ui::MENU_LABELS.len()
        {
            let rect = shared.with_state(WM_KEYDOWN, |state| {
                state.menu_bar.label_rect(index as usize)
            });
            if let Some(rect) = rect {
                shared
                    .queue
                    .borrow_mut()
                    .push_back(ShellEvent::OpenMenuGroup(index as usize, rect));
                shared.dispatch();
                return Ok(true);
            }
            return Ok(false);
        }
        let hit = shared.with_state(WM_KEYDOWN, |state| {
            let count = state.strip.tabs().len();
            (0..count)
                .flat_map(|i| [CaptionHit::Tab(i), CaptionHit::TabClose(i)])
                .chain([
                    CaptionHit::NewTab,
                    CaptionHit::Minimize,
                    CaptionHit::Maximize,
                    CaptionHit::Close,
                ])
                .find(|hit| TabStrip::widget_id(*hit) == id)
                .map(|hit| {
                    let tab = match hit {
                        CaptionHit::Tab(i) | CaptionHit::TabClose(i) => state.strip.tab_id(i),
                        _ => None,
                    };
                    (hit, tab)
                })
        });
        let Some(Some((hit, tab))) = hit else {
            return Ok(false);
        };
        match (hit, tab) {
            (CaptionHit::Tab(_), Some(tab)) => {
                self.with_strip(|strip| strip.select(tab))?;
            }
            (CaptionHit::TabClose(_), Some(tab)) => {
                shared
                    .queue
                    .borrow_mut()
                    .push_back(ShellEvent::CloseTabRequested(tab));
            }
            (CaptionHit::NewTab, _) => shared.queue.borrow_mut().push_back(ShellEvent::NewTab),
            (other, _) => shared.caption_command(other),
        }
        shared.dispatch();
        Ok(true)
    }
    /// Goes into full screen, or back out, as the View menu asks.
    pub fn toggle_full_screen(&self) -> Result<(), ShellError> {
        let shared = self.live()?;
        shared.toggle_full_screen();
        shared.dispatch();
        Ok(())
    }
    /// Says how to make a popup level's renderer. Call once, before the first menu opens.
    pub fn set_popup_renderers(
        &self,
        factory: impl FnMut(u32, u32) -> Result<Box<dyn Renderer>, qe_api::RenderError> + 'static,
    ) -> Result<(), ShellError> {
        *self.live()?.popup_renderers.borrow_mut() = Some(Box::new(factory));
        Ok(())
    }
    /// Opens a menu under `anchor`, in client dips, and returns at once. Call it to answer
    /// `ShellEvent::OpenMenuGroup`, with its rectangle, or for a menu of the owner's own.
    /// It replaces a menu that is open, which is how a switch between labels works. Called
    /// from outside the answer to `OpenMenuGroup`, it also takes the focus from the bar.
    ///
    /// The menu runs on the window's normal message loop, so the owner's other events keep
    /// coming. A chosen command arrives as `ShellEvent::RunCommand`, after every popup has
    /// gone and the bar has let go of the focus. Keys and mouse messages reach the menu
    /// alone. `WM_CLOSE`, Alt+F4 and a lost focus end it.
    pub fn open_menu(&self, model: MenuModel, anchor: ApiRect) -> Result<(), ShellError> {
        self.live()?.open_menu(model, anchor)
    }
    /// Closes the open menu, and the bar lets go of the focus. No menu open: nothing happens.
    pub fn close_menu(&self) -> Result<(), ShellError> {
        let shared = self.live()?;
        shared.end_menu(MenuEnd::Leave);
        shared.dispatch();
        Ok(())
    }
    pub fn menu_is_open(&self) -> Result<bool, ShellError> {
        Ok(self.live()?.menu_active.get())
    }
    /// The extra text of the row chosen last, such as an Open Recent file's path. Reading
    /// clears it. Read it when `ShellEvent::RunCommand` arrives.
    pub fn take_menu_chosen_data(&self) -> Result<Option<String>, ShellError> {
        Ok(self.live()?.chosen_data.borrow_mut().take())
    }
    /// Asks the next paint to repaint the whole text area.
    pub fn invalidate_content(&self) -> Result<(), ShellError> {
        let rect = self.content_rect()?;
        self.live()?.invalidate(&[rect]);
        Ok(())
    }
    /// Asks the next paint to repaint this part of the window, in dips.
    pub fn invalidate_rect(&self, rect: ApiRect) -> Result<(), ShellError> {
        self.live()?.invalidate(&[rect]);
        Ok(())
    }
    /// The cursor over the text area, such as `MouseCursor::IBeam`.
    pub fn set_content_cursor(&self, cursor: MouseCursor) -> Result<(), ShellError> {
        let shared = self.live()?;
        shared.with_state(WM_SETCURSOR, |state| state.content_cursor = cursor);
        Ok(())
    }
    /// Starts a timer that sends `ShellEvent::Timer(id)` until `kill_timer`.
    pub fn set_timer(&self, id: u32, milliseconds: u32) -> Result<(), ShellError> {
        let shared = self.live()?;
        let set = unsafe { SetTimer(Some(shared.hwnd.get()), id as usize, milliseconds, None) };
        if set == 0 {
            return Err(win32("SetTimer", windows::core::Error::from_thread()));
        }
        Ok(())
    }
    /// Stops a timer, and says whether one was running. A timer that is not running is no
    /// error: `KillTimer` then fails and leaves the last error at 0.
    pub fn kill_timer(&self, id: u32) -> Result<bool, ShellError> {
        let shared = self.live()?;
        // SAFETY: plain calls. The last error starts at 0 so that an old value cannot pass
        // for this call's own.
        unsafe { SetLastError(WIN32_ERROR(0)) };
        match unsafe { KillTimer(Some(shared.hwnd.get()), id as usize) } {
            Ok(()) => Ok(true),
            Err(e) if e.code().is_ok() => Ok(false),
            Err(e) => Err(win32("KillTimer", e)),
        }
    }
    /// Carries out what an owner's own view asked for in its `ViewContext`.
    pub fn apply_requests(&self, requests: Vec<ViewRequest>) -> Result<(), ShellError> {
        let shared = self.live()?;
        shared.apply(requests, Vec::new());
        shared.dispatch();
        Ok(())
    }
    /// Replaces the keys the window acts on by itself. An empty table sends them all to
    /// the owner as `ContentInput`.
    pub fn set_key_table(&self, table: KeyTable) -> Result<(), ShellError> {
        *self.live()?.keys.borrow_mut() = table;
        Ok(())
    }
    /// Applies a theme as `WM_THEMECHANGED` would. For tests, and to follow a setting
    /// the owner reads itself.
    pub fn apply_theme(
        &self,
        dark: bool,
        contrast: Option<ContrastColors>,
    ) -> Result<(), ShellError> {
        self.live()?.apply_theme(dark, contrast);
        Ok(())
    }
    /// The top margin last given to `DwmExtendFrameIntoClientArea`, in pixels.
    pub fn frame_top_margin(&self) -> Result<i32, ShellError> {
        Ok(self.live()?.top_margin.get())
    }
    /// With `record_system_commands`, the rectangles for which `InvalidateRect` returned
    /// success since the last call. A hidden window keeps no update region to read.
    pub fn invalidated_rects(&self) -> Result<Vec<RECT>, ShellError> {
        Ok(std::mem::take(&mut *self.live()?.invalidated.borrow_mut()))
    }
    /// With `record_system_commands`, the messages that reached `DefWindowProcW`.
    pub fn default_messages(&self) -> Result<Vec<u32>, ShellError> {
        Ok(self.live()?.default_log.borrow().clone())
    }
    pub fn focus_strip(&self) -> Result<(), ShellError> {
        self.with_strip(TabStrip::focus_strip)
    }
    pub fn frame_mode(&self) -> Result<FrameMode, ShellError> {
        let shared = self.live()?;
        let state = shared
            .state
            .try_borrow()
            .map_err(|_| ShellError::Reentered { message: 0 })?;
        Ok(state.strip.frame_mode())
    }
    pub fn dpi(&self) -> Result<u32, ShellError> {
        Ok(self.live()?.dpi.get())
    }
    /// Shows the window. Nothing else shows it.
    pub fn show(&self) -> Result<(), ShellError> {
        let shared = self.live()?;
        let hwnd = shared.hwnd.get();
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = UpdateWindow(hwnd);
        }
        shared.dispatch();
        Ok(())
    }
    /// Destroys the window, as the answer to `CloseWindowRequested`.
    pub fn destroy(&self) -> Result<(), ShellError> {
        let shared = self.live()?;
        unsafe { DestroyWindow(shared.hwnd.get()) }.map_err(|e| win32("DestroyWindow", e))
    }
    /// Events that no handler took. With a handler set, this is empty. It still works
    /// after the window is destroyed, so that a polling owner hears `WindowDestroyed`.
    pub fn take_events(&self) -> Result<Vec<ShellEvent>, ShellError> {
        let shared = self.shared.upgrade().ok_or(ShellError::WindowGone)?;
        let events = shared.queue.borrow_mut().drain(..).collect();
        Ok(events)
    }
    /// Every distinct problem so far. Also delivered as `ShellEvent::Problem`.
    pub fn problems(&self) -> Result<Vec<ShellError>, ShellError> {
        let shared = self.shared.upgrade().ok_or(ShellError::WindowGone)?;
        Ok(shared.problems.borrow().clone())
    }
    /// With `record_system_commands`, the commands that the window buttons asked for.
    pub fn system_commands(&self) -> Result<Vec<u32>, ShellError> {
        let shared = self.live()?;
        let state = shared
            .state
            .try_borrow()
            .map_err(|_| ShellError::Reentered { message: 0 })?;
        Ok(state.commands.clone())
    }
}

/// Owns one window. Dropping this destroys the window. Many can live on one thread:
/// `run_message_loop` serves them all, and the owner decides when to quit.
pub struct ShellWindow {
    handle: ShellHandle,
    shared: Rc<Shared>,
}
impl std::ops::Deref for ShellWindow {
    type Target = ShellHandle;
    fn deref(&self) -> &ShellHandle {
        &self.handle
    }
}
impl ShellWindow {
    /// Creates a hidden window. Call `show` when it is ready.
    pub fn create(
        renderer: Box<dyn Renderer>,
        measurer: Box<dyn TextMeasurer>,
        cell_width: f32,
        line_height: f32,
    ) -> Result<Self, ShellError> {
        Self::create_with(
            WindowConfig {
                cell_width,
                line_height,
                fake_dpi: None,
                ..Default::default()
            },
            renderer,
            measurer,
        )
    }
    pub fn create_with(
        config: WindowConfig,
        renderer: Box<dyn Renderer>,
        measurer: Box<dyn TextMeasurer>,
    ) -> Result<Self, ShellError> {
        Self::create_inner(config, Box::new(renderer), measurer)
    }
    /// `create_with`, and the window calls `refresh` with its `HWND` after
    /// `WM_SETTINGCHANGE`, `WM_DISPLAYCHANGE`, `WM_DPICHANGED` and a move to another
    /// monitor. For `qe-render`, pass a function that calls
    /// `BitmapRenderer::refresh_text_settings_for_window`.
    pub fn create_with_refresh<R: Renderer + 'static>(
        config: WindowConfig,
        renderer: R,
        refresh: TextSettingsRefresh<R>,
        measurer: Box<dyn TextMeasurer>,
    ) -> Result<Self, ShellError> {
        Self::create_inner(
            config,
            Box::new(WithRefresh { renderer, refresh }),
            measurer,
        )
    }
    fn create_inner(
        config: WindowConfig,
        renderer: Box<dyn RendererHolder>,
        measurer: Box<dyn TextMeasurer>,
    ) -> Result<Self, ShellError> {
        let awareness = ensure_dpi_awareness();
        let instance = unsafe { GetModuleHandleW(PCWSTR::null()) }
            .map_err(|e| win32("GetModuleHandleW", e))?;
        let class = w!("QuickEditShellWindow");
        let cursor =
            unsafe { LoadCursorW(None, IDC_ARROW) }.map_err(|e| win32("LoadCursorW", e))?;
        let wc = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance.into(),
            hCursor: cursor,
            lpszClassName: class,
            ..Default::default()
        };
        let atom = unsafe { RegisterClassW(&wc) };
        if atom == 0 {
            let error = unsafe { GetLastError() }.0;
            if !class_registration_ok(atom, error) {
                return Err(ShellError::Win32 {
                    call: "RegisterClassW",
                    message: format!("error {error}"),
                });
            }
        }
        let t = ShellTokens::from_theme(&Theme::new(ThemeKind::Light));
        let shared = Rc::new(Shared {
            clock: RefCell::new(Clock::real()),
            motion_forced: Cell::new(None),
            animation_setting_off: Cell::new(false),
            anim_timer_on: Cell::new(false),
            test_cursor: Cell::new(None),
            leave_by_test: Cell::new(false),
            fail_next_menu: Cell::new(false),
            motion_stats: RefCell::default(),
            waker: ShellWaker {
                hwnd: Arc::new(AtomicIsize::new(0)),
                posted: Arc::new(AtomicBool::new(false)),
            },
            hwnd: Cell::new(HWND::default()),
            dpi: Cell::new(96),
            fake_dpi: config.fake_dpi,
            record_commands: config.record_system_commands,
            fault: config.fault,
            monitor: Cell::new(0),
            adopted: Cell::new(false),
            top_margin: Cell::new(0),
            message_hook: RefCell::new(None),
            chord_filter: RefCell::new(None),
            default_log: RefCell::new(Vec::new()),
            invalidated: RefCell::new(Vec::new()),
            content_buttons: Cell::new(0),
            high_surrogate: Cell::new(None),
            swallow_up: Cell::new(None),
            left_held: Cell::new(false),
            answering_group: Cell::new(false),
            last_mouse: Cell::new(POINT::default()),
            ime_open: Cell::new(false),
            keys: RefCell::new(KeyTable::default()),
            painter: RefCell::new(None),
            tracking: Cell::new(Tracking::None),
            state: RefCell::new(State {
                strip: TabStrip::new(vec![Tab::new("Untitled")]),
                menu_bar: MenuBar::new(qe_api::WidgetId(10_000)),
                renderer,
                measurer,
                theme: Theme::new(ThemeKind::Light),
                dark: false,
                contrast: None,
                needs_draw: true,
                needs_painter: true,
                size: (0, 0),
                client_dips: (0.0, 0.0),
                saved: None,
                commands: Vec::new(),
                content_cursor: MouseCursor::Arrow,
                list: DisplayList::default(),
            }),
            handler: RefCell::new(None),
            queue: RefCell::new(VecDeque::new()),
            problems: RefCell::new(Vec::new()),
            dispatching: Cell::new(false),
            menu: RefCell::new(None),
            menu_active: Cell::new(false),
            popup_renderers: RefCell::new(None),
            card: RefCell::new(None),
            card_waiting: Cell::new(None),
            card_gone_at: Cell::new(f64::NEG_INFINITY),
            input_is_key: Cell::new(false),
            chosen_data: RefCell::new(None),
        });
        let raw = Rc::into_raw(shared.clone());
        let created = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                w!("QuickEdit"),
                WS_OVERLAPPEDWINDOW,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                t.min_window_width as i32,
                t.row_height as i32,
                None,
                None,
                Some(instance.into()),
                Some(raw.cast()),
            )
        };
        let hwnd = match created {
            Ok(hwnd) => hwnd,
            Err(e) => {
                if !shared.adopted.get() {
                    // The window never took its count, so this gives it back.
                    drop(unsafe { Rc::from_raw(raw) });
                }
                // Only `shared` is left. Any other count here is a leak or a double release.
                debug_assert_eq!(Rc::strong_count(&shared), 1);
                return Err(win32("CreateWindowExW", e));
            }
        };
        // From here on, dropping this value destroys the window, so a late failure
        // leaves no hidden window behind.
        let window = Self {
            handle: ShellHandle {
                shared: Rc::downgrade(&shared),
            },
            shared,
        };
        window.finish_create(hwnd, config, awareness, t)?;
        Ok(window)
    }
    fn finish_create(
        &self,
        hwnd: HWND,
        config: WindowConfig,
        awareness: Result<(), ShellError>,
        t: ShellTokens,
    ) -> Result<(), ShellError> {
        let shared = &self.shared;
        if let Err(problem) = awareness {
            shared.report(problem);
        }
        if config.fault == Some(TestFault::AfterCreate) {
            return Err(ShellError::Win32 {
                call: "finish_create",
                message: "forced by a test".into(),
            });
        }
        shared.read_animation_setting();
        shared.refresh_theme();
        // Without this the first frame keeps the standard title bar until a resize.
        let flags = SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER;
        unsafe {
            SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                flags | SWP_NOMOVE | SWP_NOSIZE | SWP_FRAMECHANGED,
            )
        }
        .map_err(|e| win32("SetWindowPos", e))?;
        let (mut outer, mut client) = (RECT::default(), RECT::default());
        unsafe {
            GetWindowRect(hwnd, &mut outer).map_err(|e| win32("GetWindowRect", e))?;
            GetClientRect(hwnd, &mut client).map_err(|e| win32("GetClientRect", e))?;
        }
        let frame_w = (outer.right - outer.left) - client.right;
        let frame_h = (outer.bottom - outer.top) - client.bottom;
        let scale = shared.scale();
        let width_dips = (t.new_window_columns * config.cell_width + t.caption_width * 3.0)
            .max(t.min_window_width);
        let height_dips = t.new_window_rows * config.line_height
            + t.row_height
            + Theme::new(ThemeKind::Light).menu_bar_height.0;
        unsafe {
            SetWindowPos(
                hwnd,
                None,
                0,
                0,
                (width_dips * scale).ceil() as i32 + frame_w,
                (height_dips * scale).ceil() as i32 + frame_h,
                flags | SWP_NOMOVE,
            )
        }
        .map_err(|e| win32("SetWindowPos", e))?;
        shared.on_size(true);
        Ok(())
    }
    pub fn handle(&self) -> ShellHandle {
        self.handle.clone()
    }
    /// The handler gets a handle, not a reference to the strip, so it can run a dialog.
    /// Paints the text area, under the row and clipped to the rectangle in the frame. It
    /// runs with no borrow held, so that it can send messages. The window has already
    /// filled the rectangle with the theme's text background.
    pub fn set_content_painter(
        &self,
        painter: impl FnMut(&mut DisplayList, ContentFrame) + 'static,
    ) {
        *self.shared.painter.borrow_mut() = Some(Box::new(painter));
    }
    pub fn set_event_handler(&self, handler: impl FnMut(&ShellHandle, ShellEvent) + 'static) {
        *self.shared.handler.borrow_mut() = Some(Box::new(handler));
        self.shared.dispatch();
    }
}
impl Drop for ShellWindow {
    fn drop(&mut self) {
        let hwnd = self.shared.hwnd.get();
        if !hwnd.is_invalid()
            && let Err(e) = unsafe { DestroyWindow(hwnd) }
        {
            eprintln!("DestroyWindow while dropping a ShellWindow: {e}");
        }
    }
}

/// Serves every window on this thread until `quit_message_loop`. It returns the code.
pub fn run_message_loop() -> Result<i32, ShellError> {
    let mut msg = MSG::default();
    loop {
        let result = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if result.0 == -1 {
            return Err(win32("GetMessageW", windows::core::Error::from_thread()));
        }
        if result.0 == 0 {
            return Ok(msg.wParam.0 as i32);
        }
        dispatch_translating(&msg);
    }
}
/// Sends one message on. A key goes to its window first, and is translated only if that
/// window wants its character. So each queued key decides for itself, however many wait.
/// A loop of another kind, such as a text service's pump, should end with this call.
pub fn dispatch_translating(msg: &MSG) {
    unsafe {
        if matches!(msg.message, WM_KEYDOWN | WM_SYSKEYDOWN) {
            SWALLOW_CHAR.set(false);
            DispatchMessageW(msg);
            if !SWALLOW_CHAR.take() {
                let _ = TranslateMessage(msg);
            }
        } else {
            let _ = TranslateMessage(msg);
            DispatchMessageW(msg);
        }
    }
}
/// Ends `run_message_loop`. No window does this on its own.
pub fn quit_message_loop(code: i32) {
    unsafe { PostQuitMessage(code) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_high_contrast_theme_gives_the_highlight_its_own_text_color() {
        let colors = ContrastColors {
            window: Color::rgb(0, 0, 0),
            window_text: Color::rgb(255, 255, 255),
            highlight: Color::rgb(26, 235, 255),
            highlight_text: Color::rgb(1, 2, 3),
            gray_text: Color::rgb(63, 242, 63),
        };
        for dark in [false, true] {
            let tokens = qe_ui::UiTokens::from_theme(&build_theme(dark, Some(colors)));
            assert_eq!(tokens.hover, colors.highlight);
            assert_eq!(tokens.hover_text, colors.highlight_text);
        }
    }

    #[test]
    fn existing_window_class_allows_second_window() {
        assert!(super::class_registration_ok(0, 1410));
        assert!(!super::class_registration_ok(0, 5));
    }
}
