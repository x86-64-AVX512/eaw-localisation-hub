use std::fs::File;
use std::io::Read;

use serde_json::{Value, json};

use crate::CliError;
use crate::protocol::{is_uuid, new_request_id};

pub(crate) const USAGE: &str = "Usage: eaw-hub <command> [options] [--json]

  status
  search --key KEY [--lang ru|en] [--offset N] [--limit N]
  read --file FILE [--key KEY] [--ticket ID]
  ticket list [--offset N] [--limit N]
  ticket read --id ID
  history list --file FILE [--ticket ID] [--offset N] [--limit N]
  history read --file FILE --id VERSION_ID [--ticket ID]
  discussion list --file FILE [--key KEY] [--id ID] [--ticket ID] [--offset N] [--limit N]
  discussion create --file FILE --key KEY --revision SHA256 --text-stdin [--ticket ID] [--request-id ID]
  discussion reply --file FILE --kind comment|suggestion --id ID --text-stdin [--ticket ID] [--request-id ID]
  suggestion preview --file FILE --key KEY --text-stdin [--ticket ID]
  suggestion submit --plan ID
  reservation list --file FILE [--key KEY] [--ticket ID] [--offset N] [--limit N]
  reservation create --file FILE --key KEY --revision SHA256 [--text-stdin] [--ticket ID] [--request-id ID]

Obtain a grant in Desktop Agent → CLI access. Supply it via EAW_HUB_CLI_TOKEN
or --token-file PATH. Text can also be read via --text-file PATH.
";

const BOOLEAN_FLAGS: &[&str] = &["json", "help", "text-stdin"];
const STRING_FLAGS: &[&str] = &[
    "key",
    "lang",
    "file",
    "ticket",
    "plan",
    "revision",
    "kind",
    "id",
    "request-id",
    "offset",
    "limit",
    "token-file",
    "text-file",
];

pub(crate) struct Command<'a> {
    pub(crate) input: Value,
    pub(crate) token_file: Option<&'a str>,
}

pub(crate) enum Invocation<'a> {
    Help,
    Command(Command<'a>),
}

fn command_spec(positionals: &str) -> Option<(&'static str, &'static str, &'static str)> {
    Some(match positionals {
        "status" => ("status", "", ""),
        "search" => ("search", "key", "lang offset limit"),
        "read" => ("read", "file", "key ticket"),
        "ticket list" => ("tickets", "", "offset limit"),
        "ticket read" => ("ticket", "id", ""),
        "history list" => ("history", "file", "ticket offset limit"),
        "history read" => ("history-read", "file id", "ticket"),
        "discussion list" => ("discussions", "file", "key id ticket offset limit"),
        "discussion create" => ("comment", "file key revision", "ticket request-id"),
        "discussion reply" => ("reply", "file kind id", "ticket request-id"),
        "suggestion preview" => ("preview", "file key", "ticket"),
        "suggestion submit" => ("submit", "plan", ""),
        "reservation list" => ("reservations", "file", "key ticket offset limit"),
        "reservation create" => ("reserve", "file key revision", "ticket request-id"),
        _ => return None,
    })
}

// Store flags in first-seen order for validation. As in Node's parseArgs, the last value wins.
#[derive(Default)]
struct Flags<'a>(Vec<(&'a str, &'a str)>);

impl<'a> Flags<'a> {
    fn set(&mut self, name: &'a str, value: &'a str) {
        if let Some((_, stored)) = self.0.iter_mut().find(|(key, _)| *key == name) {
            *stored = value;
        } else {
            self.0.push((name, value));
        }
    }

    fn get(&self, name: &str) -> Option<&'a str> {
        self.0
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| *value)
    }

    fn nonempty(&self, name: &str) -> Option<&'a str> {
        self.get(name).filter(|value| !value.is_empty())
    }
}

fn unknown_option(raw: &str) -> CliError {
    let quoted = json!(raw);
    CliError::invalid(format!(
        "Unknown option '{raw}'. To specify a positional argument starting with a '-', place it at the end of the command after '--', as in '-- {quoted}"
    ))
}

fn unknown_short_option(option: char) -> CliError {
    if option.len_utf16() == 1 {
        return unknown_option(&format!("-{option}"));
    }
    let unit = option.encode_utf16(&mut [0; 2])[0];
    let mut error = unknown_option("-\u{fffd}");
    error.message = error
        .message
        .replacen("\"-\u{fffd}\"", &format!("\"-\\u{unit:04x}\""), 1);
    error.short_option_surrogate = Some(unit);
    error
}

fn parse_flags(argv: &[String]) -> Result<(Flags<'_>, String), CliError> {
    let mut flags = Flags::default();
    let mut positionals = Vec::new();
    let mut args = argv.iter().map(String::as_str);
    'arguments: while let Some(arg) = args.next() {
        if arg == "--" {
            positionals.extend(args.map(str::to_owned));
            break;
        }
        if let Some(long) = arg.strip_prefix("--") {
            // Node recognizes an inline value only when there is an '=' after the first name character.
            let (name, inline) = if long.bytes().skip(1).any(|byte| byte == b'=') {
                let (name, value) = long.split_once('=').expect("inline option value");
                (name, Some(value))
            } else {
                (long, None)
            };
            let value = if BOOLEAN_FLAGS.contains(&name) {
                if inline.is_some() {
                    let label = if name == "help" {
                        "-h, --help".into()
                    } else {
                        format!("--{name}")
                    };
                    return Err(CliError::invalid(format!(
                        "Option '{label}' does not take an argument"
                    )));
                }
                ""
            } else if STRING_FLAGS.contains(&name) {
                match inline {
                    Some(value) => value,
                    None => match args.next() {
                        None => {
                            return Err(CliError::invalid(format!(
                                "Option '--{name} <value>' argument missing"
                            )));
                        }
                        Some(value) if value.starts_with('-') && value != "-" => {
                            return Err(CliError::invalid(format!(
                                "Option '--{name}' argument is ambiguous.\nDid you forget to specify the option argument for '--{name}'?\nTo specify an option argument starting with a dash use '--{name}=-XYZ'."
                            )));
                        }
                        Some(value) => value,
                    },
                }
            } else {
                return Err(unknown_option(&arg[..name.len() + 2]));
            };
            flags.set(name, value);
        } else if let Some(group) = arg.strip_prefix('-').filter(|v| !v.is_empty()) {
            let mut short = group.chars();
            for option in short.by_ref() {
                match option {
                    'h' => flags.set("help", ""),
                    '-' => {
                        // Expanded as the `--` terminator inside a short group.
                        positionals.extend(short.map(|option| format!("-{option}")));
                        positionals.extend(args.map(str::to_owned));
                        break 'arguments;
                    }
                    _ => return Err(unknown_short_option(option)),
                }
            }
        } else {
            positionals.push(arg.to_owned());
        }
    }
    Ok((flags, positionals.join(" ")))
}

fn number_option(value: &str) -> Result<Value, CliError> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(CliError::invalid("Offset and limit must be integers."));
    }
    if let Ok(number) = value.parse::<u64>()
        && number <= 9_007_199_254_740_991
    {
        return Ok(json!(number));
    }
    // JS Number rounds integers beyond the safe range and JSON.stringify maps Infinity to null.
    Ok(json!(value.parse::<f64>().expect("digits were validated")))
}

pub(crate) fn parse<'a>(
    argv: &'a [String],
    stdin: &mut impl Read,
) -> Result<Invocation<'a>, CliError> {
    let (flags, positionals) = parse_flags(argv)?;
    if argv.is_empty() || flags.get("help").is_some() {
        return Ok(Invocation::Help);
    }
    let Some((command, required, optional)) = command_spec(&positionals) else {
        return Err(CliError::new(
            "UNKNOWN_COMMAND",
            "Unknown command. See eaw-hub --help.",
        ));
    };
    let text_required = matches!(command, "comment" | "reply" | "preview");
    let text_allowed = text_required || command == "reserve";
    let command_options = || {
        required
            .split_whitespace()
            .chain(optional.split_whitespace())
    };
    for (name, _) in &flags.0 {
        let supported = matches!(*name, "json" | "token-file")
            || (text_allowed && matches!(*name, "text-stdin" | "text-file"))
            || command_options().any(|option| option == *name);
        if !supported {
            return Err(CliError::invalid(format!("Unexpected --{name}.")));
        }
    }
    for name in required.split_whitespace() {
        if flags.nonempty(name).is_none() {
            return Err(CliError::invalid(format!("Missing --{name}.")));
        }
    }
    let mut input = json!({"command": command});
    for (name, value) in command_options().filter_map(|name| Some((name, flags.get(name)?))) {
        match name {
            "offset" | "limit" => input[name] = number_option(value)?,
            "request-id" => input["requestId"] = json!(value),
            _ => input[name] = json!(value),
        }
    }
    let from_stdin = flags.get("text-stdin").is_some();
    let text_file = flags.nonempty("text-file");
    if text_required || from_stdin || text_file.is_some() {
        if from_stdin == text_file.is_some() {
            return Err(CliError::invalid(
                "Choose exactly one of --text-stdin and --text-file.",
            ));
        }
        let (maximum, trim) = match command {
            "preview" => (16 * 1024, true),
            "reserve" => (1024, true),
            _ => (2048, false),
        };
        let text = if let Some(path) = text_file {
            read_file(path, maximum, trim, "text-file")?
        } else {
            read_text(stdin, maximum, trim, "Could not read standard input.")?
        };
        input["text"] = json!(text);
    }
    if matches!(command, "comment" | "reply" | "reserve") && input["requestId"].is_null() {
        input["requestId"] = json!(new_request_id()?);
    }
    if let Some(id) = input["requestId"]
        .as_str()
        .or_else(|| input["plan"].as_str())
        && !id.is_empty()
        && !is_uuid(id)
    {
        return Err(CliError::invalid("Expected a lowercase UUID."));
    }
    Ok(Invocation::Command(Command {
        input,
        token_file: flags.nonempty("token-file"),
    }))
}

pub(crate) fn read_token_file(path: &str) -> Result<String, CliError> {
    read_file(path, 1024, false, "token-file")
}

fn read_file(
    path: &str,
    maximum: usize,
    trim_line_ending: bool,
    option: &str,
) -> Result<String, CliError> {
    let unreadable = format!("Could not read --{option}.");
    let file = File::open(path).map_err(|_| CliError::invalid(&unreadable))?;
    read_text(file, maximum, trim_line_ending, &unreadable)
}

fn read_text(
    source: impl Read,
    maximum: usize,
    trim_line_ending: bool,
    unreadable: &str,
) -> Result<String, CliError> {
    let mut bytes = Vec::new();
    let read_limit = maximum + if trim_line_ending { 2 } else { 0 };
    source
        .take((read_limit + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| CliError::invalid(unreadable))?;
    let oversized = || CliError::invalid(format!("Input exceeds {maximum} bytes."));
    if bytes.len() > read_limit {
        return Err(oversized());
    }
    let mut bytes = bytes.as_slice();
    if trim_line_ending {
        bytes = bytes
            .strip_suffix(b"\r\n")
            .or_else(|| bytes.strip_suffix(b"\n"))
            .unwrap_or(bytes);
    }
    if bytes.len() > maximum {
        return Err(oversized());
    }
    // TextDecoder strips the UTF-8 BOM after the size check.
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    String::from_utf8(bytes.to_vec()).map_err(|_| CliError::invalid("Input must be valid UTF-8."))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(args: &[&str], stdin: &[u8]) -> Result<Value, CliError> {
        let argv: Vec<_> = args.iter().map(|arg| (*arg).into()).collect();
        match parse(&argv, &mut &*stdin)? {
            Invocation::Command(command) => Ok(command.input),
            Invocation::Help => panic!("expected a command"),
        }
    }

    #[test]
    fn command_and_options_follow_node_parse_args() {
        assert_eq!(
            command(
                &[
                    "--limit=02",
                    "ticket",
                    "--offset",
                    "000",
                    "list",
                    "--limit",
                    "3"
                ],
                b""
            )
            .unwrap(),
            json!({"command":"tickets", "offset":0, "limit":3})
        );
        assert_eq!(
            command(&["--file=-", "--", "read"], b"").unwrap(),
            json!({"command":"read", "file":"-"})
        );
        assert_eq!(
            command(&["ticket list", "--offset=9007199254740993"], b"").unwrap()["offset"].as_f64(),
            Some(9_007_199_254_740_992.0)
        );
        let overflow = format!("--offset={}", "9".repeat(400));
        assert!(command(&["ticket list", &overflow], b"").unwrap()["offset"].is_null());
    }

    #[test]
    fn reports_argument_errors_in_node_order() {
        for (args, message) in [
            (
                &["status", "--id", "a", "--key", "b"][..],
                "Unexpected --id.",
            ),
            (&["read", "--file="][..], "Missing --file."),
            (
                &["ticket list", "--limit=٣"][..],
                "Offset and limit must be integers.",
            ),
            (&["--file"][..], "Option '--file <value>' argument missing"),
            (
                &["--help=false"][..],
                "Option '-h, --help' does not take an argument",
            ),
            (
                &["--file", "--json"][..],
                "Option '--file' argument is ambiguous.\nDid you forget to specify the option argument for '--file'?\nTo specify an option argument starting with a dash use '--file=-XYZ'.",
            ),
            (
                &["suggestion", "submit", "--plan", "UPPERCASE"][..],
                "Expected a lowercase UUID.",
            ),
            (
                &["suggestion", "preview", "--file=f", "--key=k"][..],
                "Choose exactly one of --text-stdin and --text-file.",
            ),
            (
                &[
                    "reservation create",
                    "--file=f",
                    "--key=k",
                    "--revision=r",
                    "--text-stdin",
                    "--text-file=f",
                ][..],
                "Choose exactly one of --text-stdin and --text-file.",
            ),
        ] {
            let error = command(args, b"").unwrap_err();
            assert_eq!(error.code, "INVALID_ARGUMENT", "{args:?}");
            assert_eq!(error.message, message, "{args:?}");
        }
        assert_eq!(
            command(&["--", "-h"], b"").unwrap_err().code,
            "UNKNOWN_COMMAND"
        );
    }

    #[test]
    fn creates_v4_ids_only_when_a_write_id_is_absent() {
        let args = [
            "discussion create",
            "--file=f",
            "--key=k",
            "--revision=r",
            "--text-stdin",
        ];
        let generated = command(&args, b"note\r\n").unwrap();
        let id = generated["requestId"].as_str().unwrap();
        assert!(is_uuid(id));
        assert_eq!(&id[14..15], "4");
        assert!(b"89ab".contains(&id.as_bytes()[19]));
        assert_eq!(generated["text"], "note\r\n");
        let explicit = command(&[args.as_slice(), &["--request-id="]].concat(), b"note").unwrap();
        assert_eq!(explicit["requestId"], "");
    }

    #[test]
    fn enforces_byte_limits_and_trims_only_one_line_ending() {
        for (command_name, maximum, trim) in [
            ("suggestion preview", 16 * 1024, true),
            ("reservation create", 1024, true),
            ("discussion create", 2048, false),
            ("discussion reply", 2048, false),
        ] {
            let mut args = vec![command_name, "--file=f", "--text-stdin"];
            match command_name {
                "discussion reply" => args.extend(["--kind=comment", "--id=i"]),
                "suggestion preview" => args.push("--key=k"),
                _ => args.extend(["--key=k", "--revision=r"]),
            }
            let edge = "Ж".repeat(maximum / 2);
            let allowed = if trim {
                format!("{edge}\r\n")
            } else {
                edge.clone()
            };
            assert_eq!(command(&args, allowed.as_bytes()).unwrap()["text"], edge);
            let over = format!("{allowed}x");
            assert_eq!(
                command(&args, over.as_bytes()).unwrap_err().message,
                format!("Input exceeds {maximum} bytes.")
            );
        }
        let read = |bytes: &[u8]| read_text(bytes, 1024, true, "stdin error");
        assert_eq!(read(b"\xef\xbb\xbf\r\n\n").unwrap(), "\r\n");
        assert_eq!(read(b"a\r").unwrap(), "a\r");
        assert_eq!(read(b"a\n").unwrap(), "a");
        assert_eq!(
            read(b"\xff\n").unwrap_err().message,
            "Input must be valid UTF-8."
        );
        let edge = vec![b'x'; 1024];
        assert!(read_text(edge.as_slice(), 1024, false, "token file error").is_ok());
        assert_eq!(
            read_text(
                [edge.as_slice(), b"\n"].concat().as_slice(),
                1024,
                false,
                "token file error"
            )
            .unwrap_err()
            .message,
            "Input exceeds 1024 bytes."
        );
    }
}
