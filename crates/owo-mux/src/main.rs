use std::process::ExitCode;

use owo_ctl::CaptureRequest;
use owo_mux::TARGET_REFRESH_HZ;
use owo_mux::clock::ManualClock;
use owo_mux::headless::HeadlessMuxHost;
use owo_mux::render_target::MetalOffscreenTarget;

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    if let Some(flag) = args.next() {
        if flag == "--headless-capture" {
            let out_path = args.next();
            let req = CaptureRequest {
                surface: Some("mux".into()),
                out_path,
                width: None,
                height: None,
                scale: Some(1.0),
                include_layout_rects: true,
                host_id: None,
                extra: serde_json::Map::new(),
            };
            match MetalOffscreenTarget::new()
                .and_then(|target| HeadlessMuxHost::new(target, ManualClock::new(0)).capture(&req))
                .and_then(|res| {
                    serde_json::to_string_pretty(&res)
                        .map_err(|e| owo_mux::render_target::RenderError::CommandExecution(e.to_string()))
                }) {
                Ok(json) => {
                    println!("{json}");
                    return ExitCode::SUCCESS;
                }
                Err(err) => {
                    eprintln!("owo-mux headless capture error: {err}");
                    return ExitCode::FAILURE;
                }
            }
        }
    }

    println!(
        "owo-mux {} ({TARGET_REFRESH_HZ}Hz Metal/GPUI viewer, protocol {})",
        env!("CARGO_PKG_VERSION"),
        owo_ctl::PROTOCOL_VERSION
    );
    ExitCode::SUCCESS
}
