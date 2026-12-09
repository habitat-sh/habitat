use habitat_common::{FeatureFlag,
                     ui::{UI,
                          UIWriter}};

use hab::cli_driver_with_args;
use std::ffi::OsString;

fn main() {
    let args: Vec<OsString> = std::env::args_os().collect();
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let args = match hab::studio_env::prepare(args) {
        Ok(Some(invocation)) => {
            for (key, value) in invocation.environment {
                // prepare enforces the transfer policy on the receiving side before returning.
                // SAFETY: this is before creating the Tokio runtime, logger, or any threads.
                unsafe { std::env::set_var(key, value) };
            }
            invocation.args
        }
        Ok(None) => return,
        Err(error) => {
            eprintln!("Unable to transfer the Studio environment: {}", error);
            std::process::exit(1);
        }
    };
    run(args);
}

#[tokio::main]
async fn run(args: Vec<OsString>) {
    env_logger::init();
    let mut ui = UI::default_with_env();
    let features = FeatureFlag::from_env(&mut ui);
    if let Err(e) = cli_driver_with_args(&mut ui, features, args).await {
        let exit_code = e.exit_code();
        ui.fatal(e).unwrap();
        std::process::exit(exit_code)
    }
}
