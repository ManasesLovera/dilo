#![forbid(unsafe_code)]

use std::{env, process::ExitCode};

use dilo::{browser, command, config};

const USAGE: &str =
    "usage: dilo <run | cmd \"<command>\" | native-host | install-native-host [--dir <dir>]>";

/// Exit status for wrong usage or an unknown command.
const BAD_INPUT: u8 = 2;

fn main() -> ExitCode {
    let args: Vec<String> = env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["run"] => {
            load_config();
            not_implemented("run")
        }
        ["cmd", phrase] => {
            // The phrase is not echoed: it may hold private text.
            if command::parse(phrase, &load_config().apps).is_none() {
                eprintln!("dilo: not a command");
                return ExitCode::from(BAD_INPUT);
            }
            not_implemented("cmd")
        }
        // Browsers pass their own arguments to a native messaging host.
        ["native-host", args @ ..] => browser::native_host(&owned(args)),
        ["install-native-host", args @ ..] => browser::install_native_host(&owned(args)),
        _ => {
            eprintln!("{USAGE}");
            ExitCode::from(BAD_INPUT)
        }
    }
}

fn owned(args: &[&str]) -> Vec<String> {
    args.iter().map(|arg| (*arg).to_owned()).collect()
}

fn load_config() -> config::Config {
    let Some(path) = config::default_path() else {
        return config::Config::default();
    };
    let (config, errors) = config::Config::load(&path);
    for error in errors {
        eprintln!("dilo: {error}");
    }
    config
}

fn not_implemented(subcommand: &str) -> ExitCode {
    eprintln!("dilo: `{subcommand}` is not implemented yet");
    ExitCode::FAILURE
}
