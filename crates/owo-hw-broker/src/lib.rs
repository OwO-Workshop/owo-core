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
    build_ability_manifest, run_headless_self_capture, run_owod_service_loop,
    run_owod_service_loop_with_stop, run_sim_attach_client_loop, ActionDispatchOutcome,
    AdapterMode, AssetUploadParams, DrawOutcome, DrawRequestParams, HwBroker, HwBrokerConfig,
    HwStatusResult, InjectOutcome, LeaseReleaseParams, LedOutcome, LedRequestParams,
    PermissionActionTaken, PermissionItem, PermissionStatus, PermissionsState,
    RequestPermissionMode, RequestPermissionOutcome, RequestPermissionParams, SimRequestParams,
    SimStatusResult, ToneOutcome, ToneRequestParams, ToneSnapshot, EVENT_TOPIC_INPUT_KEY,
    HW_SERVICE_ID, PERMISSIONS_SCHEMA_VERSION, PERMISSION_WATCH_POLL_INTERVAL_MS,
    PERMISSION_WATCH_TTL_MS, STATE_KEY_DISPLAY_ACTIVE, STATE_KEY_PERMISSIONS,
};
pub use cobs::{
    cobs_decode, cobs_encode, cobs_encoded_len, compute_asset_blake3, decode_draw_packet_cobs,
    decode_tone_packet_cobs, encode_draw_batch_cobs, encode_tone_packet_cobs,
    validate_terminal_packet_cobs, AssetUploadOutcome, PsramAsset, PsramAssetCache, TonePacket,
    DEFAULT_PSRAM_BUDGET_BYTES, DEFAULT_TONE_DUTY, DEFAULT_TONE_VOLUME, MAX_COBS_PACKET_BYTES,
    MAX_TONE_DURATION_MS, MAX_TONE_DUTY, MAX_TONE_FREQ_HZ, MAX_TONE_VOLUME, MIN_TONE_DURATION_MS,
    MIN_TONE_DUTY, MIN_TONE_FREQ_HZ, OP_TONE,
};
pub use error::HwError;
pub use framebuffer::{
    ensure_captures_dir, resolve_owo_home, write_atomic_0600, Rgb565Framebuffer,
    BURN_IN_SHIFT_PERIOD_MS, DISPLAY_HEIGHT, DISPLAY_WIDTH, MAX_DRAW_TEXT_SCALE,
};
pub use hash::{
    blake3_hash, blake3_hex, encode_rgba_png, rgb565_to_rgba8, rgb8_to_rgb565, sha256_hex,
};
pub use lease::{
    AudioPolicy, DisplayActiveState, LeaseAcquireParams, LeaseOwnerIdentity, LeaseProcWatcher,
    LeaseTier, LeaseTransition, SurfaceLease, SurfaceLeaseStack, MAX_LEASE_TTL_MS,
    MAX_OVERLAY_TTL_MS,
};
pub use sim_window::{
    run_sim_window, SimKeyAction, SimWindowBridge, SimWindowLayout, SIM_WINDOW_HEIGHT,
    SIM_WINDOW_WIDTH,
};
pub use usb::{
    classify_hid_open_return, decode_pad_key_report, decode_pad_led_report,
    encode_pad_heartbeat_report, encode_pad_key_report, encode_pad_led_report,
    AlwaysGrantedPermissionBackend, HidManagerSession, HidOpenError, InputMonitoringAccess,
    LedCommand, LedMode, LedSlotState, PadActor, PadKey, PadKeyEvent, PadKeyReport, PadTransport,
    PermissionBackend, RealUsbPadTransport, RealUsbTerminalTransport, SystemPermissionBackend,
    TerminalActor, TerminalSubmitOutcome, TerminalTransport, VirtualPadTransport,
    VirtualTerminalTransport, INPUT_MONITORING_PERMISSION_ID, INPUT_MONITORING_SETTINGS_URL,
    K_IO_RETURN_NOT_PERMITTED, MIN_FRAME_INTERVAL_MS, PAD_CHORD_WINDOW_MS,
    PAD_HEARTBEAT_INTERVAL_MS, PAD_HEARTBEAT_TIMEOUT_MS, PAD_LED_COUNT, PAD_LED_MASK_ALL,
    RAW_HID_OP_LED, RAW_HID_REPORT_LEN, RAW_HID_USAGE_PAGE, USB_SETTLE_DELAY_MS, USB_VID_OWO_PAD,
    USB_VID_OWO_TERMINAL,
};
