use std::process::ExitCode;

use farm_cli::args::{Command, HELP, parse_args};
use farm_cli::client::{SessionConfig, run_session};

#[tokio::main]
async fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let command = match parse_args(argv) {
        Ok(command) => command,
        Err(err) => {
            eprintln!("error: {err}\n\n{HELP}");
            return ExitCode::from(2);
        }
    };
    let Command::Run(args) = command else {
        println!("{HELP}");
        return ExitCode::SUCCESS;
    };

    // tokio-tungstenite enables rustls without a provider; `wss://` needs one
    // installed before the first dial (plain `ws://` never touches it).
    #[allow(deprecated)] // rustls 0.23 deprecates the non-PQ ring provider.
    let _ = rustls::crypto::ring::default_provider().install_default();

    let summary = run_session(SessionConfig::from_args(&args)).await;
    ExitCode::from(summary.exit_code)
}
