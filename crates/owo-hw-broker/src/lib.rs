//! `owo-hw-broker` (`service_id = "hw"`): Zone B1, zero-network, buddy-blind and
//! `display.mode`-blind hardware broker with independent `OwO Pad` (`VID 0x1209`) and
//! `OwO Terminal` (`VID 0x303A`) USB actors, a 4-tier priority surface lease stack with
//! 0-RTT shadow-buffer resume and `EVFILT_PROC` cleanup, and 3 interchangeable adapters
//! (Real USB, Headless Virtual `hw.inject`/`hw.capture`, and Live Simulator `owo hw sim`).

pub mod broker;
pub mod cobs;
pub mod error;
pub mod framebuffer;
pub mod hash;
pub mod lease;
pub mod sim_window;
pub mod usb;

pub use broker::{
    ActionDispatchOutcome, AdapterMode, AssetUploadParams, DrawOutcome, DrawRequestParams,
    EVENT_TOPIC_INPUT_KEY, HW_SERVICE_ID, HwBroker, HwBrokerConfig, HwStatusResult, InjectOutcome,
    LeaseReleaseParams, ManualClock, STATE_KEY_DISPLAY_ACTIVE, SimRequestParams, SimStatusResult,
    build_ability_manifest, run_headless_self_capture, run_owod_service_loop,
};
pub use cobs::{
    AssetUploadOutcome, DEFAULT_PSRAM_BUDGET_BYTES, MAX_COBS_PACKET_BYTES, PsramAsset,
    PsramAssetCache, cobs_decode, cobs_encode, compute_asset_blake3, decode_draw_packet_cobs,
    encode_draw_batch_cobs,
};
pub use error::HwError;
pub use framebuffer::{
    BURN_IN_SHIFT_PERIOD_MS, DISPLAY_HEIGHT, DISPLAY_WIDTH, Rgb565Framebuffer,
    ensure_captures_dir, hardware_layout_rects, resolve_owo_home, write_atomic_0600,
};
pub use hash::{blake3_hash, blake3_hex, encode_rgba_png, rgb8_to_rgb565, rgb565_to_rgba8, sha256_hex};
pub use lease::{
    AudioPolicy, DisplayActiveState, LeaseAcquireParams, LeaseOwnerIdentity, LeaseProcWatcher,
    LeaseTier, LeaseTransition, MAX_LEASE_TTL_MS, MAX_OVERLAY_TTL_MS, SurfaceLease,
    SurfaceLeaseStack,
};
pub use sim_window::{
    SIM_WINDOW_HEIGHT, SIM_WINDOW_WIDTH, SimKeyAction, SimWindowBridge, SimWindowLayout,
    run_sim_window,
};
pub use usb::{
    MIN_FRAME_INTERVAL_MS, PAD_CHORD_WINDOW_MS, PAD_HEARTBEAT_INTERVAL_MS,
    PAD_HEARTBEAT_TIMEOUT_MS, PadActor, PadKey, PadKeyEvent, PadKeyReport, PadTransport,
    RAW_HID_REPORT_LEN, RAW_HID_USAGE_PAGE, RealUsbPadTransport, RealUsbTerminalTransport,
    TARGET_30FPS_INTERVAL_MS, TerminalActor, TerminalSubmitOutcome, TerminalTransport,
    USB_SETTLE_DELAY, USB_SETTLE_DELAY_MS, USB_VID_OWO_PAD, USB_VID_OWO_TERMINAL,
    VirtualPadTransport, VirtualTerminalTransport, decode_pad_key_report,
    encode_pad_heartbeat_report, encode_pad_key_report,
};
