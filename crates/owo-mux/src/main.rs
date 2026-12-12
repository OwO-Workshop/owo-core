use owo_mux::TARGET_REFRESH_HZ;

fn main() {
    println!(
        "owo-mux {} ({TARGET_REFRESH_HZ}Hz Metal/GPUI viewer, protocol {})",
        env!("CARGO_PKG_VERSION"),
        owo_ctl::PROTOCOL_VERSION
    );
}
