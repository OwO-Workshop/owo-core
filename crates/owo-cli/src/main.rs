use std::io;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = if args.first().map(String::as_str) == Some("bridge-stdio") {
        owo_cli::bridge_cmd::run_bridge_stdio_process(&args[1..])
    } else if args.first().map(String::as_str) == Some("mcp") {
        owo_cli::mcp::run_mcp_stdio_process(&args[1..])
    } else {
        let stdin = io::stdin();
        let stdout = io::stdout();
        owo_cli::run_cli_with_io(&args, stdin.lock(), stdout.lock())
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(owo_cli::rpc_client::RpcError::ChildExited(code)) => ExitCode::from(code),
        Err(err) => {
            eprintln!("{}", err.format_three_part());
            ExitCode::FAILURE
        }
    }
}
