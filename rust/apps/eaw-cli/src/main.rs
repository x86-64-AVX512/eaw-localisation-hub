mod args;
mod protocol;

use std::io::{self, Write};
use std::process::ExitCode;

use serde_json::{Value, json};

use args::{Invocation, USAGE};

#[derive(Debug)]
struct CliError {
    code: &'static str,
    message: String,
    request_id: Option<String>,
    short_option_surrogate: Option<u16>,
}

impl CliError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            request_id: None,
            short_option_surrogate: None,
        }
    }

    fn invalid(message: impl Into<String>) -> Self {
        Self::new("INVALID_ARGUMENT", message)
    }

    fn failed() -> Self {
        Self::new("REQUEST_FAILED", "The CLI could not complete the request.")
    }

    fn output(self, json: bool) -> (bool, String) {
        let mut error = json!({"code": self.code, "message": self.message});
        if let Some(request_id) = self.request_id {
            error["requestId"] = json!(request_id);
        }
        let (stderr, mut text) = output(&json!({"ok": false, "error": error}), json);
        if let Some(unit) = self.short_option_surrogate.filter(|_| json) {
            // JSON.stringify escapes the lone UTF-16 unit reported by parseArgs.
            text = text.replacen('\u{fffd}', &format!("\\u{unit:04x}"), 1);
        }
        (stderr, text)
    }
}

fn run(argv: &[String]) -> Result<Option<Value>, CliError> {
    let Invocation::Command(command) = args::parse(argv, &mut io::stdin().lock())? else {
        return Ok(None);
    };
    let token = match command.token_file {
        Some(path) => args::read_token_file(path)?,
        None => std::env::var_os("EAW_HUB_CLI_TOKEN")
            .map(|value| value.to_string_lossy().into_owned())
            .unwrap_or_default(),
    };
    let token =
        token.trim_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}');
    let grant = protocol::Grant::parse(token)
        .ok_or_else(|| CliError::new("GRANT_REQUIRED", "Obtain a CLI grant from Desktop Agent."))?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| CliError::failed())?;
    runtime
        .block_on(protocol::execute(grant, token, &command.input))
        .map(Some)
}

fn output(result: &Value, json: bool) -> (bool, String) {
    if json {
        return (false, format!("{result}\n"));
    }
    if result["ok"] == false {
        let error = &result["error"];
        let code = error["code"].as_str().unwrap_or("undefined");
        let message = error["message"].as_str().unwrap_or("undefined");
        let mut line = format!("{code}: {message}");
        if let Some(id) = error["requestId"].as_str().filter(|id| !id.is_empty()) {
            line.push_str(&format!(" ({id})"));
        }
        line.push('\n');
        return (true, line);
    }
    (false, format!("{result:#}\n"))
}

fn main() -> ExitCode {
    let argv: Vec<_> = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    // Node chooses the output mode from the raw argv, even on a parse error or after `--`.
    let json = argv.iter().any(|arg| arg == "--json");
    let (failed, (stderr, message)) = match run(&argv) {
        Ok(Some(result)) => (result["ok"] == false, output(&result, json)),
        Ok(None) if json => (
            false,
            output(&json!({"ok": true, "data": {"help": USAGE}}), true),
        ),
        Ok(None) => (false, (false, USAGE.into())),
        Err(error) => (true, error.output(json)),
    };
    let written = if stderr {
        io::stderr().lock().write_all(message.as_bytes())
    } else {
        io::stdout().lock().write_all(message.as_bytes())
    };
    if failed || written.is_err() {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_match_cli_output_in_both_modes() {
        let invalid = || CliError::invalid("Input must be valid UTF-8.");
        assert_eq!(
            invalid().output(false),
            (
                true,
                "INVALID_ARGUMENT: Input must be valid UTF-8.\n".into()
            )
        );
        assert_eq!(invalid().output(true), (false, "{\"ok\":false,\"error\":{\"code\":\"INVALID_ARGUMENT\",\"message\":\"Input must be valid UTF-8.\"}}\n".into()));

        let id = "00112233-4455-6677-8899-aabbccddeeff";
        let failure = || CliError {
            request_id: Some(id.into()),
            ..CliError::new("OUTCOME_UNKNOWN", "Retry.")
        };
        assert_eq!(
            failure().output(false).1,
            format!("OUTCOME_UNKNOWN: Retry. ({id})\n")
        );
        assert_eq!(
            failure().output(true).1,
            format!(
                "{{\"ok\":false,\"error\":{{\"code\":\"OUTCOME_UNKNOWN\",\"message\":\"Retry.\",\"requestId\":\"{id}\"}}}}\n"
            )
        );
    }
}
