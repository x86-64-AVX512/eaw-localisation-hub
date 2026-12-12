#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

#[cfg(windows)]
#[forbid(unsafe_code)]
mod launch;
#[cfg(windows)]
mod singleton;
#[cfg(windows)]
mod webview;
#[cfg(windows)]
mod window;

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    std::process::ExitCode::from(run())
}

#[cfg(not(windows))]
fn main() {
    eprintln!("EaWReview requires Windows and Microsoft Edge WebView2 Runtime.");
    std::process::exit(1);
}

#[cfg(windows)]
fn run() -> u8 {
    use eaw_win::{UiLanguage, local_data_dir};
    use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_ICONINFORMATION};
    use zeroize::Zeroizing;

    let data = local_data_dir().ok();
    let language = UiLanguage::load(data.as_deref());
    let title = window::title(language, launch::WindowKind::Review);
    let mut args = std::env::args_os().skip(1);
    let Some(argument) = args.next().filter(|_| args.next().is_none()) else {
        window::message(
            None,
            title,
            language.choose(
                "Launch Review through EaW Hub Agent or Launch EaW Hub Review.cmd.",
                "Запускайте Review через EaW Hub Agent или Launch EaW Hub Review.cmd.",
            ),
            MB_ICONINFORMATION,
        );
        return 2;
    };
    let argument = Zeroizing::new(argument.into_string().unwrap_or_default());
    let Some(launch) = launch::Launch::parse(&argument) else {
        window::message(
            None,
            title,
            language.choose(
                "Invalid Review launch address.",
                "Некорректный адрес запуска Review.",
            ),
            MB_ICONERROR,
        );
        return 3;
    };
    drop(argument);
    let Some(data) = data.filter(|data| launch.listener_verified(&data.join("review-host"))) else {
        window::message(None, title, language.choose(
            "Could not verify the local Desktop Agent. Restart Agent and open Review again.",
            "Не удалось подтвердить локальное подключение к Desktop Agent. Перезапустите Agent и откройте Review снова.",
        ), MB_ICONERROR);
        return 3;
    };
    let _apartment = match webview::Apartment::initialise() {
        Ok(apartment) => apartment,
        Err(_) => return 1,
    };
    let mut property = None;
    let mut mutex = None;
    if launch.english() {
        let Some(payload) = launch.navigation_payload() else {
            return 3;
        };
        let key = launch.window_key();
        let executable = match std::env::current_exe() {
            Ok(path) => path,
            Err(_) => return 4,
        };
        match singleton::elect(&key, &executable, &payload) {
            Ok(singleton::Election::Forwarded) => return 0,
            Ok(singleton::Election::Owner(owner)) => {
                property = Some(singleton::property(&key));
                mutex = Some(owner);
            }
            Err(_) => return 4,
        }
    }
    let result = window::run(launch, data, language, property);
    drop(mutex);
    result
}
