use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;

use eaw_win::UiLanguage;
use webview2_com::Microsoft::Web::WebView2::Win32::{ICoreWebView2, ICoreWebView2Controller};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    DC_BRUSH, FillRect, GetMonitorInfoW, GetStockObject, HBRUSH, HDC, MONITOR_DEFAULTTOPRIMARY,
    MONITORINFO, MonitorFromPoint, SetDCBrushColor,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, HSTRING, PCWSTR, w};
use zeroize::Zeroizing;

use crate::launch::{Launch, WindowKind};
use crate::{singleton, webview};

const CLASS: PCWSTR = w!("EaWLocalisationHubReviewWindow");
const WEBVIEW_FAILED: u32 = WM_APP + 1;
pub(crate) const BACKGROUND: (u8, u8, u8) = (0x11, 0x14, 0x1a);

pub(crate) struct Review {
    pub(crate) launch: Launch,
    pub(crate) endpoint_directory: PathBuf,
    profile_directory: PathBuf,
    language: UiLanguage,
    property: Option<HSTRING>,
    hwnd: Cell<Option<HWND>>,
    url: RefCell<Zeroizing<String>>,
    navigation: Cell<u64>,
    browser: RefCell<Option<webview::Browser>>,
    pub(crate) ready: Cell<bool>,
    exit_code: Cell<u8>,
}

impl Review {
    pub(crate) fn hwnd(&self) -> Option<HWND> {
        self.hwnd.get()
    }

    pub(crate) fn install_browser(&self, browser: webview::Browser) {
        self.browser.replace(Some(browser));
        self.resize();
    }

    pub(crate) fn post_close(&self) {
        self.post(WM_CLOSE);
    }

    pub(crate) fn report_webview_failure(&self) {
        self.post(WEBVIEW_FAILED);
    }

    fn post(&self, message: u32) {
        if let Some(window) = self.hwnd() {
            // SAFETY: This UI thread owns the live HWND. These internal messages carry no pointers.
            let _ = unsafe { PostMessageW(Some(window), message, WPARAM(0), LPARAM(0)) };
        }
    }

    fn controller(&self) -> Option<ICoreWebView2Controller> {
        self.browser
            .borrow()
            .as_ref()
            .map(webview::Browser::controller)
    }

    fn webview(&self) -> Option<ICoreWebView2> {
        self.browser.borrow().as_ref().map(webview::Browser::view)
    }

    fn resize(&self) {
        if let (Some(window), Some(controller)) = (self.hwnd(), self.controller()) {
            let mut bounds = RECT::default();
            // SAFETY: The HWND and controller belong to this UI thread. Bounds is a writable
            // local RECT and SetBounds takes it by value.
            unsafe {
                if GetClientRect(window, &mut bounds).is_ok() {
                    let _ = controller.SetBounds(bounds);
                }
            }
        }
    }

    fn moved(&self) {
        if let Some(controller) = self.controller() {
            // SAFETY: The controller is live on its owning UI thread.
            let _ = unsafe { controller.NotifyParentWindowPositionChanged() };
        }
    }

    pub(crate) fn navigate(&self) -> bool {
        if self.hwnd().is_none() {
            return false;
        }
        if !self.ready.get() {
            return true; // Keep the latest request while WebView2 resets the old permission.
        }
        if let Some(view) = self.webview()
            && self.launch.listener_verified(&self.endpoint_directory)
        {
            let url = Zeroizing::new(
                self.url
                    .borrow()
                    .encode_utf16()
                    .chain([0])
                    .collect::<Vec<_>>(),
            );
            return webview::navigate(&view, &url).is_ok();
        }
        false
    }

    fn forward(&self, payload: &str) -> bool {
        if self.property.is_none() {
            return false;
        }
        let Some(fragment) = self.launch.navigation_fragment(payload) else {
            return false;
        };
        if !self.launch.listener_verified(&self.endpoint_directory) {
            return false;
        }
        let sequence = self.navigation.get().wrapping_add(1);
        self.navigation.set(sequence);
        self.url
            .replace(self.launch.url(Some((sequence, fragment))));
        if self.navigate() {
            if let Some(window) = self.hwnd() {
                activate(window);
            }
            true
        } else {
            self.report_webview_failure();
            false
        }
    }

    fn fatal(&self, text: &str) {
        self.exit_code.set(1);
        message(
            self.hwnd(),
            title(self.language, self.launch.kind()),
            text,
            MB_ICONERROR,
        );
        if let Some(window) = self.hwnd() {
            // SAFETY: Synchronous destruction of the HWND on its own UI thread.
            let _ = unsafe { DestroyWindow(window) };
        }
    }

    fn destroyed(&self, window: HWND) {
        self.hwnd.set(None);
        self.ready.set(false);
        if let Some(property) = &self.property {
            singleton::unpublish(window, property);
        }
        let browser = self.browser.take();
        drop(browser);
        // SAFETY: WM_DESTROY runs on the window's message loop thread, where this quit is read.
        unsafe { PostQuitMessage(self.exit_code.get().into()) };
    }
}

pub(crate) fn title(language: UiLanguage, kind: WindowKind) -> &'static str {
    match kind {
        WindowKind::EnglishOriginal => language.choose(
            "EaW Localisation Hub – English original",
            "EaW Localisation Hub – Английский оригинал",
        ),
        WindowKind::ControlPanel => language.choose(
            "EaW Localisation Hub – Control Panel",
            "EaW Localisation Hub – Панель управления",
        ),
        WindowKind::Deployer => language.choose(
            "EaW Localisation Hub – Deployer",
            "EaW Localisation Hub – Развёртывание сервера",
        ),
        WindowKind::Review => language.choose(
            "EaW Localisation Hub – Review",
            "EaW Localisation Hub – Рецензирование",
        ),
    }
}

pub(crate) fn message(parent: Option<HWND>, title: &str, body: &str, style: MESSAGEBOX_STYLE) {
    let title = HSTRING::from(title);
    let body = HSTRING::from(body);
    // SAFETY: The optional parent is the live UI-thread window; both NUL-terminated strings stay
    // live for the duration of this synchronous dialog request.
    unsafe {
        MessageBoxW(
            parent,
            PCWSTR(body.as_ptr()),
            PCWSTR(title.as_ptr()),
            MB_OK | style,
        )
    };
}

pub(crate) fn run(
    launch: Launch,
    data: PathBuf,
    language: UiLanguage,
    property: Option<HSTRING>,
) -> u8 {
    let window_title = HSTRING::from(title(language, launch.kind()));
    let state = Rc::new(Review {
        url: RefCell::new(launch.url(None)),
        launch,
        endpoint_directory: data.join("review-host"),
        profile_directory: data.join("WebView2"),
        language,
        property,
        hwnd: Cell::new(None),
        browser: RefCell::new(None),
        ready: Cell::new(false),
        navigation: Cell::new(0),
        exit_code: Cell::new(0),
    });
    let window = match create_window(&state, &window_title) {
        Ok(window) => window,
        Err(code) => return code,
    };
    if let Some(property) = &state.property
        && singleton::publish(window, property).is_err()
    {
        state.fatal(language.choose(
            "Could not register the English original window.",
            "Не удалось зарегистрировать окно английского оригинала.",
        ));
        return 1;
    }

    if state.launch.english() {
        activate(window);
    } else {
        // SAFETY: This UI thread owns the already positioned and themed HWND.
        let _ = unsafe { ShowWindow(window, SW_SHOWNORMAL) };
    }
    if webview::start(&state, &state.profile_directory).is_err() {
        state.report_webview_failure();
    }
    let code = message_loop();
    if let Some(window) = state.hwnd() {
        // SAFETY: If GetMessage failed, destroy the HWND before dropping the state referenced by it.
        let _ = unsafe { DestroyWindow(window) };
    }
    code
}

fn create_window(state: &Rc<Review>, title: &HSTRING) -> Result<HWND, u8> {
    // SAFETY: Set DPI awareness before querying screen coordinates or creating an HWND.
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let work = work_area();
    // SAFETY: The class uses the specified static
    // callback. The borrowed Review remains alive until the HWND has been destroyed.
    let window = unsafe {
        let module = GetModuleHandleW(None).map_err(|_| 5_u8)?;
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(window_proc),
            hInstance: module.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hIcon: LoadIconW(None, IDI_APPLICATION).unwrap_or_default(),
            lpszClassName: CLASS,
            ..Default::default()
        };
        if RegisterClassExW(&class) == 0 {
            return Err(5);
        }
        let window = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            CLASS,
            PCWSTR(title.as_ptr()),
            WS_OVERLAPPEDWINDOW,
            work.left + (work.right - work.left) / 2,
            work.top + (work.bottom - work.top) / 2,
            1,
            1,
            None,
            None,
            Some(module.into()),
            Some(Rc::as_ptr(state).cast()),
        )
        .map_err(|_| 6_u8)?;
        let dark: BOOL = true.into();
        let _ = DwmSetWindowAttribute(
            window,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&dark as *const BOOL).cast(),
            size_of::<BOOL>() as u32,
        );
        let dpi = GetDpiForWindow(window).max(96);
        let bounds = initial_bounds(work, dpi, state.launch.kind());
        let _ = SetWindowPos(
            window,
            None,
            bounds.left,
            bounds.top,
            bounds.right - bounds.left,
            bounds.bottom - bounds.top,
            SWP_NOACTIVATE | SWP_NOZORDER,
        );
        window
    };
    Ok(window)
}

fn work_area() -> RECT {
    let mut point = POINT::default();
    let mut monitor = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: POINT and MONITORINFO are writable, and the monitor handle is selected by Win32.
    unsafe {
        let _ = GetCursorPos(&mut point);
        let handle = MonitorFromPoint(point, MONITOR_DEFAULTTOPRIMARY);
        if GetMonitorInfoW(handle, &mut monitor).as_bool() {
            return monitor.rcWork;
        }
    }
    RECT {
        left: 0,
        top: 0,
        right: 1024,
        bottom: 768,
    }
}

fn initial_bounds(work: RECT, dpi: u32, kind: WindowKind) -> RECT {
    let (width, height) = (work.right - work.left, work.bottom - work.top);
    let scaled = |size| size * dpi as i32 / 96;
    let (max_w, max_h) = match kind {
        WindowKind::ControlPanel => (1040, 760),
        WindowKind::Deployer => (760, 720),
        WindowKind::Review | WindowKind::EnglishOriginal => (1500, 900),
    };
    let target_width = (width * 9 / 10).min(scaled(max_w));
    let target_height = (height * 9 / 10).min(scaled(max_h));
    let left = work.left + (width - target_width) / 2;
    let top = work.top + (height - target_height) / 2;
    RECT {
        left,
        top,
        right: left + target_width,
        bottom: top + target_height,
    }
}

fn activate(window: HWND) {
    // SAFETY: The caller owns a live top-level HWND on this thread. Toggling z-order briefly
    // brings it forward when launched from another WebView, with no persistent topmost flag.
    unsafe {
        let _ = ShowWindow(window, SW_RESTORE);
        let _ = SetWindowPos(
            window,
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
        let _ = SetWindowPos(
            window,
            Some(HWND_NOTOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
        );
        let _ = BringWindowToTop(window);
        let _ = SetForegroundWindow(window);
        let _ = SetFocus(Some(window));
    }
}

fn message_loop() -> u8 {
    let mut message = MSG::default();
    // SAFETY: Standard UI-thread message pump; only dispatch messages successfully read by Win32.
    unsafe {
        loop {
            match GetMessageW(&mut message, None, 0, 0).0 {
                0 => return message.wParam.0 as u8,
                -1 => return 1,
                _ => {
                    let _ = TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            }
        }
    }
}

unsafe extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_NCCREATE {
        // SAFETY: Win32 supplies a CREATESTRUCTW during WM_NCCREATE. Our class passes a borrowed
        // Review in lpCreateParams, whose owning Rc outlives the HWND and all its callbacks.
        unsafe {
            let create = &*(lparam.0 as *const CREATESTRUCTW);
            let state = &*create.lpCreateParams.cast::<Review>();
            state.hwnd.set(Some(window));
            SetWindowLongPtrW(window, GWLP_USERDATA, create.lpCreateParams as isize);
            return DefWindowProcW(window, message, wparam, lparam);
        }
    }
    // SAFETY: Only WM_NCCREATE stores the valid pointer to Review, and WM_NCDESTROY clears it.
    // Borrowing it here never transfers ownership and all callbacks run on the same thread.
    let state = unsafe { (GetWindowLongPtrW(window, GWLP_USERDATA) as *const Review).as_ref() };
    if let Some(state) = state {
        match message {
            WM_COPYDATA => {
                // SAFETY: Win32 owns the COPYDATA buffer until this WM_COPYDATA callback returns.
                let accepted = unsafe { singleton::copy_payload(lparam) }
                    .is_some_and(|payload| state.forward(&payload));
                return LRESULT(isize::from(accepted));
            }
            WEBVIEW_FAILED => {
                state.fatal(state.language.choose(
                    "Could not configure WebView2. Check the Microsoft Edge WebView2 Runtime.",
                    "Не удалось настроить WebView2. Проверьте Microsoft Edge WebView2 Runtime.",
                ));
                return LRESULT(0);
            }
            WM_SIZE => state.resize(),
            WM_MOVE => state.moved(),
            WM_ERASEBKGND => {
                return LRESULT(isize::from(paint_background(
                    window,
                    HDC(wparam.0 as *mut _),
                )));
            }
            WM_DPICHANGED => {
                // SAFETY: WM_DPICHANGED supplies a live RECT describing the new screen bounds.
                unsafe {
                    let suggested = &*(lparam.0 as *const RECT);
                    let _ = SetWindowPos(
                        window,
                        None,
                        suggested.left,
                        suggested.top,
                        suggested.right - suggested.left,
                        suggested.bottom - suggested.top,
                        SWP_NOACTIVATE | SWP_NOZORDER,
                    );
                }
                return LRESULT(0);
            }
            WM_DESTROY => state.destroyed(window),
            WM_NCDESTROY => {
                // SAFETY: Stop exposing the state after the final window callback.
                unsafe { SetWindowLongPtrW(window, GWLP_USERDATA, 0) };
            }
            _ => {}
        }
    }
    // SAFETY: Forward unhandled and standard lifecycle messages with their original parameters.
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

fn paint_background(window: HWND, dc: HDC) -> bool {
    let mut area = RECT::default();
    let (r, g, b) = BACKGROUND;
    let color = COLORREF(u32::from(r) | (u32::from(g) << 8) | (u32::from(b) << 16));
    // SAFETY: WM_ERASEBKGND supplies a live DC. The stock DC brush is owned by Win32, and its
    // previous color is restored before returning to the caller.
    unsafe {
        if GetClientRect(window, &mut area).is_err() {
            return false;
        }
        let previous = SetDCBrushColor(dc, color);
        let drawn = FillRect(dc, &area, HBRUSH(GetStockObject(DC_BRUSH).0)) != 0;
        let _ = SetDCBrushColor(dc, previous);
        drawn
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_is_centered_and_constrained_to_the_monitor_work_area() {
        let laptop = RECT {
            left: -1366,
            top: 0,
            right: 0,
            bottom: 728,
        };
        assert_eq!(
            initial_bounds(laptop, 144, WindowKind::Review),
            RECT {
                left: -1298,
                top: 36,
                right: -69,
                bottom: 691
            }
        );
        let large = RECT {
            left: 0,
            top: 0,
            right: 3840,
            bottom: 2100,
        };
        assert_eq!(
            initial_bounds(large, 96, WindowKind::Review),
            RECT {
                left: 1170,
                top: 600,
                right: 2670,
                bottom: 1500
            }
        );
        let panel = initial_bounds(large, 96, WindowKind::ControlPanel);
        assert_eq!(panel.right - panel.left, 1040);
        assert_eq!(panel.bottom - panel.top, 760);
    }
}
