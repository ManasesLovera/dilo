#![forbid(unsafe_code)]

use std::{env, process::ExitCode};

use dilo::{app, browser, command, config, desktop, ipc};

const USAGE: &str = "usage: dilo <run | cmd \"<command>\" | box | native-host | install-native-host [--dir <dir>] | install-autostart [--dir <dir>] | remove-autostart [--dir <dir>] | install-gnome-extension [--dir <dir>] [--from <dir>] | install>";

/// Exit status for wrong usage or an unknown command.
const BAD_INPUT: u8 = 2;

fn main() -> ExitCode {
    let args: Vec<String> = env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["run"] => app::run(load_config()),
        ["cmd", phrase] => {
            // The phrase is not echoed: it may hold private text.
            if command::parse(phrase, &load_config().apps).is_none() {
                eprintln!("dilo: not a command");
                return ExitCode::from(BAD_INPUT);
            }
            let runtime_dir = match ipc::runtime_dir() {
                Ok(dir) => dir,
                Err(error) => {
                    eprintln!("dilo: {error}");
                    return ExitCode::FAILURE;
                }
            };
            let path = ipc::command_socket_path(&runtime_dir);
            match ipc::request_command(&path, phrase) {
                Ok(ipc::Reply::Ok { result }) => {
                    println!("{result}");
                    ExitCode::SUCCESS
                }
                Ok(ipc::Reply::Error { message }) => {
                    eprintln!("dilo: {message}");
                    ExitCode::FAILURE
                }
                Err(error) => {
                    eprintln!("dilo: is dilo run active? {error}");
                    ExitCode::FAILURE
                }
            }
        }
        ["box"] => {
            let runtime_dir = match ipc::runtime_dir() {
                Ok(dir) => dir,
                Err(error) => {
                    eprintln!("dilo: {error}");
                    return ExitCode::FAILURE;
                }
            };
            let path = ipc::command_socket_path(&runtime_dir);
            match ipc::request_box(&path) {
                Ok(ipc::Reply::Ok { result }) => {
                    println!("{result}");
                    ExitCode::SUCCESS
                }
                Ok(ipc::Reply::Error { message }) => {
                    eprintln!("dilo: {message}");
                    ExitCode::FAILURE
                }
                Err(error) => {
                    eprintln!("dilo: is dilo run active? {error}");
                    ExitCode::FAILURE
                }
            }
        }
        // Browsers pass their own arguments to a native messaging host.
        ["native-host", args @ ..] => browser::native_host(&owned(args)),
        ["install-native-host", args @ ..] => browser::install_native_host(&owned(args)),
        ["install-autostart", args @ ..] => desktop::install_autostart_command(&owned(args)),
        ["remove-autostart", args @ ..] => desktop::remove_autostart_command(&owned(args)),
        ["install-gnome-extension", args @ ..] => {
            desktop::install_gnome_extension_command(&owned(args))
        }
        ["install", args @ ..] => desktop::install_command(&owned(args)),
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
