use std::ffi::c_void;
use std::marker::PhantomData;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::rc::{Rc, Weak};

use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::{
    CreateCoreWebView2ControllerCompletedHandler, CreateCoreWebView2EnvironmentCompletedHandler,
    DownloadStartingEventHandler, LaunchingExternalUriSchemeEventHandler,
    NavigationStartingEventHandler, NewWindowRequestedEventHandler,
    PermissionRequestedEventHandler, SetPermissionStateCompletedHandler,
    WebMessageReceivedEventHandler, WebResourceRequestedEventHandler, take_pwstr,
};
use windows::Win32::Foundation::{E_POINTER, HWND};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::core::{Error, HRESULT, HSTRING, Interface, PCWSTR, PWSTR, Result, w};

use crate::window::{BACKGROUND, Review};

// webview2-com-sys ships the SDK's static loader and adds its architecture-specific link path.
// The generated loader function uses a DLL import, so bind only this entry point directly.
#[link(name = "WebView2LoaderStatic", kind = "static")]
unsafe extern "system" {
    fn CreateCoreWebView2EnvironmentWithOptions(
        browser_executable_folder: PCWSTR,
        user_data_folder: PCWSTR,
        options: *mut c_void,
        completed: *mut c_void,
    ) -> HRESULT;
}

pub(crate) struct Apartment(PhantomData<Rc<()>>);

impl Apartment {
    pub(crate) fn initialise() -> Result<Self> {
        // SAFETY: The calling thread is the UI thread. A successful call is balanced in Drop on
        // that same thread (the guard is not Send), after all WebView interfaces have closed.
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()? };
        Ok(Self(PhantomData))
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: This guard represents a successful CoInitializeEx on the current thread.
        unsafe { CoUninitialize() };
    }
}

pub(crate) struct Browser {
    controller: ICoreWebView2Controller,
    view: ICoreWebView2,
}

impl Browser {
    fn new(controller: ICoreWebView2Controller) -> Result<Self> {
        // SAFETY: The callback supplies a live controller on its owning STA thread.
        match unsafe { controller.CoreWebView2() } {
            Ok(view) => Ok(Self { controller, view }),
            Err(error) => {
                close(&controller);
                Err(error)
            }
        }
    }

    pub(crate) fn controller(&self) -> ICoreWebView2Controller {
        self.controller.clone()
    }

    pub(crate) fn view(&self) -> ICoreWebView2 {
        self.view.clone()
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        close(&self.controller);
    }
}

fn close(controller: &ICoreWebView2Controller) {
    // SAFETY: The controller is still live on its owning STA thread. Explicit close removes event
    // registrations and releases the browser before the COM apartment shuts down.
    let _ = unsafe { controller.Close() };
}

pub(crate) fn navigate(view: &ICoreWebView2, url: &[u16]) -> Result<()> {
    assert_eq!(url.last(), Some(&0));
    // SAFETY: The caller holds a live STA WebView and the NUL-terminated URL outlives Navigate.
    unsafe { view.Navigate(PCWSTR(url.as_ptr())) }
}

pub(crate) fn start(state: &Rc<Review>, profile: &Path) -> Result<()> {
    let weak = Rc::downgrade(state);
    let completed =
        CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(move |result, env| {
            if let Some(state) = weak.upgrade()
                && let Some(window) = state.hwnd()
                && result
                    .and_then(|()| create_controller(&state, window, required(env)?))
                    .is_err()
            {
                state.report_webview_failure();
            }
            Ok(())
        }));
    let profile: Vec<_> = profile.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: This is the SDK loader's C ABI. The profile string is NUL-terminated and the COM
    // callback lives across the call; the loader retains a reference for asynchronous completion.
    unsafe {
        CreateCoreWebView2EnvironmentWithOptions(
            PCWSTR::null(),
            PCWSTR(profile.as_ptr()),
            std::ptr::null_mut(),
            completed.as_raw(),
        )
        .ok()
    }
}

fn required<T>(value: Option<T>) -> Result<T> {
    value.ok_or_else(|| Error::from_hresult(E_POINTER))
}

fn create_controller(
    state: &Rc<Review>,
    window: HWND,
    env: ICoreWebView2Environment,
) -> Result<()> {
    let weak = Rc::downgrade(state);
    let completed = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(
        move |result, controller| {
            if let Some(state) = weak.upgrade().filter(|state| state.hwnd().is_some()) {
                if result
                    .and_then(|()| configure(&state, Browser::new(required(controller)?)?))
                    .is_err()
                {
                    state.report_webview_failure();
                }
            } else if let Some(controller) = controller {
                close(&controller);
            }
            Ok(())
        },
    ));
    // SAFETY: The environment, owning STA and live window are from the environment callback.
    // WebView2 takes a COM reference to the callback for asynchronous completion.
    unsafe { env.CreateCoreWebView2Controller(window, &completed) }
}

fn configure(state: &Rc<Review>, browser: Browser) -> Result<()> {
    apply_settings(&browser.view)?;
    register_handlers(&browser.view, Rc::downgrade(state))?;
    let (r, g, b) = BACKGROUND;
    // SAFETY: The controller is live on the owning STA. A successful cast means the controller
    // supports the opaque background color API; Run has a matching dark native background.
    unsafe {
        browser
            .controller
            .cast::<ICoreWebView2Controller2>()?
            .SetDefaultBackgroundColor(COREWEBVIEW2_COLOR {
                A: 255,
                R: r,
                G: g,
                B: b,
            })?;
    }
    let controller = browser.controller();
    let view = browser.view();
    state.install_browser(browser);
    // SAFETY: Bounds are set and all handlers are installed before exposing the live controller.
    unsafe { controller.SetIsVisible(true)? };
    reset_file_permission(state, &view)
}

fn apply_settings(view: &ICoreWebView2) -> Result<()> {
    // SAFETY: The view and settings interfaces are live on their owning STA and the setters
    // take boolean values by value. Any unsupported restriction aborts configuration.
    unsafe {
        let settings = view.Settings()?;
        settings.SetAreDefaultContextMenusEnabled(false)?;
        settings.SetAreDevToolsEnabled(false)?;
        settings.SetAreHostObjectsAllowed(false)?;
        settings.SetIsStatusBarEnabled(false)?;
        settings.SetIsWebMessageEnabled(true)?;
        settings
            .cast::<ICoreWebView2Settings3>()?
            .SetAreBrowserAcceleratorKeysEnabled(false)?;
        let settings = settings.cast::<ICoreWebView2Settings4>()?;
        settings.SetIsGeneralAutofillEnabled(false)?;
        settings.SetIsPasswordAutosaveEnabled(false)
    }
}

fn register_handlers(view: &ICoreWebView2, state: Weak<Review>) -> Result<()> {
    register_network_filter(view, state.clone())?;
    let weak = state.clone();
    let navigation = NavigationStartingEventHandler::create(Box::new(move |_, args| {
        let args = required(args)?;
        // SAFETY: The event supplies a live STA object and Uri allocates a COM string.
        let uri = read_string(|out| unsafe { args.Uri(out) });
        let allowed = uri.is_ok_and(|uri| navigation_allowed(&weak, &uri));
        if allowed {
            return Ok(());
        }
        // SAFETY: The event args are live and owned by this callback for the cancellation.
        unsafe { args.SetCancel(true) }
    }));
    let new_window = NewWindowRequestedEventHandler::create(Box::new(|_, args| {
        // SAFETY: The event args are valid for this call and marking handled suppresses the popup.
        unsafe { required(args)?.SetHandled(true) }
    }));
    let weak = state.clone();
    let permission = PermissionRequestedEventHandler::create(Box::new(move |_, args| {
        handle_permission(&required(args)?, &weak)
    }));
    let web_message = WebMessageReceivedEventHandler::create(Box::new(move |_, args| {
        if let Some(state) = state.upgrade() {
            handle_web_message(required(args)?, &state);
        }
        Ok(())
    }));
    let download = DownloadStartingEventHandler::create(Box::new(|_, args| {
        let args = required(args)?;
        // SAFETY: The event args are live for these synchronous setters. Cancel the transfer and
        // mark it handled so there is no download dialog.
        unsafe {
            args.SetCancel(true)?;
            args.SetHandled(true)
        }
    }));
    let external = LaunchingExternalUriSchemeEventHandler::create(Box::new(|_, args| {
        // SAFETY: The event args are live and allow cancellation before the external launch.
        unsafe { required(args)?.SetCancel(true) }
    }));

    let mut registration = 0;
    // SAFETY: Each add takes its own reference to the handler and writes a token to the live
    // scratch variable. Browser::drop closes the controller and releases all registrations.
    unsafe {
        view.add_NavigationStarting(&navigation, &mut registration)?;
        view.add_FrameNavigationStarting(&navigation, &mut registration)?;
        view.add_NewWindowRequested(&new_window, &mut registration)?;
        view.add_PermissionRequested(&permission, &mut registration)?;
        view.add_WebMessageReceived(&web_message, &mut registration)?;
        view.cast::<ICoreWebView2_4>()?
            .add_DownloadStarting(&download, &mut registration)?;
        view.cast::<ICoreWebView2_18>()?
            .add_LaunchingExternalUriScheme(&external, &mut registration)
    }
}

fn navigation_allowed(state: &Weak<Review>, uri: &str) -> bool {
    uri == "about:blank"
        || state.upgrade().is_some_and(|state| {
            state.ready.get()
                && state.launch.is_agent_source(uri)
                && state.launch.listener_verified(&state.endpoint_directory)
        })
}

fn register_network_filter(view: &ICoreWebView2, state: Weak<Review>) -> Result<()> {
    // SAFETY: These COM interfaces are used on their owning STA. The empty in-memory response
    // supplies an HTTP status without sending the original document request to the network.
    let blocked = unsafe {
        view.cast::<ICoreWebView2_2>()?
            .Environment()?
            .CreateWebResourceResponse(
                None,
                403,
                w!("Forbidden"),
                w!("Cache-Control: no-store\r\n"),
            )?
    };
    let handler = WebResourceRequestedEventHandler::create(Box::new(move |_, args| {
        let args = required(args)?;
        // SAFETY: The event supplies a live STA request; read_string frees the returned URI.
        let uri = unsafe { args.Request() }
            .and_then(|request| read_string(|out| unsafe { request.Uri(out) }));
        if uri.is_ok_and(|uri| navigation_allowed(&state, &uri)) {
            return Ok(());
        }
        // SAFETY: The handler keeps the live, empty response for this synchronous setter.
        unsafe { args.SetResponse(&blocked) }
    }));
    let mut registration = 0;
    // SAFETY: Register for the live STA view before Navigate. Some early iframe requests miss
    // WebResourceRequested. Agent's frame-src policy blocks off-origin requests there, and the
    // navigation handlers independently prevent an unverified document from being displayed.
    unsafe {
        view.add_WebResourceRequested(&handler, &mut registration)?;
        let filters = view.cast::<ICoreWebView2_22>()?;
        for pattern in [w!("http://*"), w!("https://*")] {
            filters.AddWebResourceRequestedFilterWithRequestSourceKinds(
                pattern,
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
                COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_ALL,
            )?;
        }
        Ok(())
    }
}

fn read_string(get: impl FnOnce(*mut PWSTR) -> Result<()>) -> Result<String> {
    let mut value = PWSTR::null();
    let result = get(&mut value);
    let text = take_pwstr(value); // Copies and frees the COM allocation, including on failure.
    result.map(|()| text)
}

fn handle_permission(
    args: &ICoreWebView2PermissionRequestedEventArgs,
    state: &Weak<Review>,
) -> Result<()> {
    let mut kind = COREWEBVIEW2_PERMISSION_KIND_UNKNOWN_PERMISSION;
    // SAFETY: The event args are valid for the duration of this handler; both out parameters are
    // writable and the URI returned by COM is freed by read_string.
    let local_file_picker = unsafe { args.PermissionKind(&mut kind) }.is_ok()
        && kind == COREWEBVIEW2_PERMISSION_KIND_FILE_READ_WRITE
        && read_string(|out| unsafe { args.Uri(out) }).is_ok_and(|uri| {
            state.upgrade().is_some_and(|state| {
                state.ready.get()
                    && state.launch.is_agent_source(&uri)
                    && state.launch.listener_verified(&state.endpoint_directory)
            })
        });
    // SAFETY: SetSavesInProfile is available only after a successful interface query. If it is
    // unavailable, deny even the file request. DEFAULT leaves file access to the user's picker.
    unsafe {
        let ephemeral = args
            .cast::<ICoreWebView2PermissionRequestedEventArgs3>()
            .and_then(|args| args.SetSavesInProfile(false))
            .is_ok();
        args.SetState(if ephemeral && local_file_picker {
            COREWEBVIEW2_PERMISSION_STATE_DEFAULT
        } else {
            COREWEBVIEW2_PERMISSION_STATE_DENY
        })
    }
}

fn handle_web_message(args: ICoreWebView2WebMessageReceivedEventArgs, state: &Review) {
    // SAFETY: The event supplies a live STA object. Source and message both use the COM allocator.
    let trusted = read_string(|out| unsafe { args.Source(out) })
        .is_ok_and(|uri| state.launch.is_agent_source(&uri));
    // The Agent can stop or retire the endpoint as it tells its already loaded page to close.
    // Closing this window is the only capability of this message.
    if trusted
        && read_string(|out| unsafe { args.TryGetWebMessageAsString(out) })
            .is_ok_and(|message| message == "hub-session-ended")
    {
        state.post_close();
    }
}

fn reset_file_permission(state: &Rc<Review>, view: &ICoreWebView2) -> Result<()> {
    let weak = Rc::downgrade(state);
    let completed = SetPermissionStateCompletedHandler::create(Box::new(move |result| {
        if let Some(state) = weak.upgrade().filter(|state| state.hwnd().is_some()) {
            if result.is_ok() {
                state.ready.set(true);
                if state.navigate() {
                    return Ok(());
                }
            }
            state.report_webview_failure();
        }
        Ok(())
    }));
    let origin = HSTRING::from(state.launch.origin());
    // SAFETY: The profile interfaces belong to the live STA view. The NUL-terminated origin and
    // completion handler remain valid for the call, and COM retains the handler until completion.
    unsafe {
        view.cast::<ICoreWebView2_13>()?
            .Profile()?
            .cast::<ICoreWebView2Profile4>()?
            .SetPermissionState(
                COREWEBVIEW2_PERMISSION_KIND_FILE_READ_WRITE,
                PCWSTR(origin.as_ptr()),
                COREWEBVIEW2_PERMISSION_STATE_DEFAULT,
                &completed,
            )
    }
}
