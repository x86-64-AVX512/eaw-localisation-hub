//! Windows Review entry point shared by the client shortcut and the Agent UI.
use crate::review_host::{
    ReviewEndpoint, host_command, is_valid_endpoint, running_review_owns_port,
};
use crate::review_server::ReviewDiscoveryRecord;
use crate::tracked_fs::open_verified_tracked_file;
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Deserialize)]
struct LastReview {
    schema: u32,
    path: PathBuf,
    #[serde(default)]
    ticket: String,
}

fn read_record<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes)).ok()
}

pub(crate) enum LiveSessionLookup {
    Live(ReviewDiscoveryRecord),
    NotRunning,
    Unverified(String),
}

pub(crate) async fn inspect_live_session(state: &Path) -> LiveSessionLookup {
    let Some(record): Option<ReviewDiscoveryRecord> =
        read_record(&state.join("review-session.json"))
    else {
        return LiveSessionLookup::NotRunning;
    };
    let Some(port) = record
        .origin
        .strip_prefix("http://127.0.0.1:")
        .and_then(|s| s.parse().ok())
    else {
        return LiveSessionLookup::NotRunning;
    };
    let endpoint = ReviewEndpoint {
        schema: record.schema,
        port,
        token: record.token.clone(),
    };
    if !is_valid_endpoint(&endpoint)
        || record.origin != format!("http://127.0.0.1:{port}")
        || !eaw_win::owns_loopback_listener(port, record.pid)
    {
        return LiveSessionLookup::NotRunning;
    }
    if !running_review_owns_port(&endpoint).await {
        return LiveSessionLookup::Unverified(
            "Запущенный Desktop Agent не ответил на проверку локального порта.".into(),
        );
    }
    LiveSessionLookup::Live(record)
}

pub(crate) async fn live_session(state: &Path) -> Option<ReviewDiscoveryRecord> {
    match inspect_live_session(state).await {
        LiveSessionLookup::Live(record) => Some(record),
        LiveSessionLookup::NotRunning | LiveSessionLookup::Unverified(_) => None,
    }
}

async fn start_agent(
    exe: &Path,
    root: &Path,
    state: &Path,
) -> Result<ReviewDiscoveryRecord, String> {
    let mut child = match crate::desktop_commands::spawn_configured_agent(exe, root, state) {
        Ok(Some(child)) => Some(child),
        Ok(None) => {
            // No saved configuration yet: open the native settings panel so the user can configure Agent.
            crate::desktop_commands::open_panel(exe, root, &[]).map_err(|e| e.to_string())?;
            None
        }
        Err(err) => return Err(err.to_string()),
    };
    tokio::time::timeout(Duration::from_secs(25), async {
        loop {
            if let Some(session) = live_session(state).await {
                return Ok(session);
            }
            if let Some(ref mut proc) = child
                && proc.try_wait().map_err(|e| e.to_string())?.is_some()
            {
                let _ = crate::desktop_commands::open_panel(exe, root, &[]);
                return Err(format!(
                    "Desktop Agent exited before starting. See {}",
                    state.join("logs").display()
                ));
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .map_err(|_| "Desktop Agent did not start in time. Check Agent settings.".to_owned())?
}

fn last_review(state: &Path, repo: &Path) -> Option<LastReview> {
    let last: LastReview = read_record(&state.join("last-review.json"))?;
    if last.schema != 1 || !last.path.is_absolute() {
        return None;
    }
    open_verified_tracked_file(repo, &last.path, false).ok()?;
    Some(last)
}

fn review_url(
    session: &ReviewDiscoveryRecord,
    path: &Path,
    ticket: &str,
) -> Result<String, String> {
    let mut fragment = url::form_urlencoded::Serializer::new(String::new());
    fragment
        .append_pair("token", &session.token)
        .append_pair("path", path.to_str().ok_or("Invalid Unicode file name")?);
    if !ticket.is_empty() {
        fragment.append_pair("ticket", ticket);
    }
    Ok(format!("{}/#{}", session.origin, fragment.finish()))
}

pub async fn launch(args: &[String]) -> Result<(), String> {
    let file = match args {
        [] => None,
        [file] => Some(file),
        [flag, file] if flag.eq_ignore_ascii_case("-FilePath") => Some(file),
        _ => return Err("Usage: eaw-agent review [FILE]".into()),
    };
    let state = eaw_win::local_data_dir().map_err(|err| err.to_string())?;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let bin = exe.parent().ok_or("Missing application directory")?;
    let (root, host) = if bin.join("client-metadata.json").is_file()
        || bin.join("review/EaWReview.exe").is_file()
    {
        (bin.to_owned(), bin.join("review/EaWReview.exe"))
    } else {
        let project = bin
            .ancestors()
            .nth(3)
            .ok_or("Missing project directory")?
            .to_owned();
        let host = project.join("dist/EawReview/EaWReview.exe");
        (project, host)
    };
    if !host.is_file() {
        return Err("EaWReview.exe was not found. Build or reinstall the client.".into());
    }
    let session = match live_session(&state).await {
        Some(session) => session,
        None => start_agent(&exe, &root, &state).await?,
    };
    let access: serde_json::Value = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(22))
        .build()
        .map_err(|e| e.to_string())?
        .get(format!("{}/api/review-access", session.origin))
        .bearer_auth(&session.token)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|e| e.to_string())?
        .json()
        .await
        .map_err(|e| e.to_string())?;
    if access["allowed"] != true {
        return Err(access["error"]
            .as_str()
            .unwrap_or("Review access denied")
            .into());
    }
    let repo = Path::new(&session.repository);
    let (path, ticket) = if let Some(file) = file {
        (
            std::path::absolute(file).map_err(|e| e.to_string())?,
            String::new(),
        )
    } else if let Some(last) = last_review(&state, repo) {
        (last.path, last.ticket)
    } else {
        let Some(path) = eaw_win::pick_localisation(&repo.join("localisation/russian"))
            .map_err(|e| e.to_string())?
        else {
            return Ok(());
        };
        (path, String::new())
    };
    open_verified_tracked_file(repo, &path, false).map_err(|e| e.to_string())?;
    host_command(&host, &review_url(&session, &path, &ticket)?)
        .current_dir(host.parent().ok_or("Missing Review directory")?)
        .spawn()
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restores_in_repo_file_and_encodes_review_fragment() {
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let dir = root.join("localisation/russian");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("Книга + мир & #1_l_russian.yml");
        std::fs::write(&path, "l_russian:\n").unwrap();
        let record = serde_json::json!({"schema":1,"path":path,"ticket":"abc"});
        std::fs::write(root.join("last-review.json"), record.to_string()).unwrap();
        let last = last_review(&root, &root).unwrap();
        assert!(last_review(&root, &dir).is_none());
        let session = ReviewDiscoveryRecord {
            schema: 1,
            pid: 1,
            origin: "http://127.0.0.1:3210".into(),
            token: "a".repeat(43),
            repository: root.display().to_string(),
            workspace: "main".into(),
        };
        let url = review_url(&session, &last.path, &last.ticket).unwrap();
        let fragment = url.split_once("/#").unwrap().1;
        let fields: std::collections::HashMap<_, _> =
            url::form_urlencoded::parse(fragment.as_bytes()).collect();
        assert_eq!(fields["path"], path.to_string_lossy());
        assert_eq!(fields["ticket"], "abc");
        assert_eq!(fields["token"], session.token);
        std::fs::remove_dir_all(root).unwrap();
    }
}
