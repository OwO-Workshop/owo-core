/// The 4 local bootstrap commands allowed before dialing `owod.sock`.
pub const LOCAL_BOOTSTRAP_COMMANDS: [&str; 4] = ["daemon", "doctor", "update", "mcp"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    Version,
    LocalBootstrap(String),
    ServiceCall { service: String, action: String },
}

pub fn parse_route(args: &[&str]) -> Route {
    match args {
        ["--version" | "-V" | "version"] => Route::Version,
        [cmd, ..] if LOCAL_BOOTSTRAP_COMMANDS.contains(cmd) => {
            Route::LocalBootstrap((*cmd).to_owned())
        }
        [service, action, ..] => Route::ServiceCall {
            service: (*service).to_owned(),
            action: (*action).to_owned(),
        },
        _ => Route::Version,
    }
}

fn main() {
    let owned_args: Vec<String> = std::env::args().skip(1).collect();
    let borrowed: Vec<&str> = owned_args.iter().map(String::as_str).collect();
    match parse_route(&borrowed) {
        Route::Version => {
            println!(
                "owo {} (protocol {})",
                env!("CARGO_PKG_VERSION"),
                owo_ctl::PROTOCOL_VERSION
            );
        }
        Route::LocalBootstrap(cmd) => {
            println!("owo: local bootstrap command '{cmd}' (Wave 0 stub)");
        }
        Route::ServiceCall { service, action } => {
            println!("owo: rpc service.call {service}.{action} over owod.sock (Wave 0 stub)");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_bootstrap_and_service_calls_without_direct_db() {
        assert_eq!(parse_route(&["--version"]), Route::Version);
        assert_eq!(
            parse_route(&["doctor", "--fix"]),
            Route::LocalBootstrap("doctor".to_owned())
        );
        assert_eq!(
            parse_route(&["mux", "list"]),
            Route::ServiceCall {
                service: "mux".to_owned(),
                action: "list".to_owned(),
            }
        );
    }
}
