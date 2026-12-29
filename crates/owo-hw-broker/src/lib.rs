//! `owo-hw-broker` (`service_id = "hw"`): Zone B1, zero-network, buddy-blind and
//! biome-blind hardware broker with independent `OwO Pad` (`VID 0x1209`) and
//! `OwO Terminal` (`VID 0x303A`) USB actors, a 4-tier priority surface lease stack with
//! 0-RTT shadow-buffer resume and `EVFILT_PROC` cleanup, and a unified `DisplayFrameStream`
//! 2-adapter seam (`owod` `stream.open` `shm` + `OWOR` in production, in-memory slot in unit tests).

pub mod broker;
pub mod cobs;
pub mod display_stream;
pub mod error;
pub mod framebuffer;
pub mod hash;
pub mod lease;
pub mod sim_window;
pub mod usb;

pub use broker::{
    build_ability_manifest, run_headless_self_capture, run_owod_service_loop,
    run_owod_service_loop_with_stop, run_owod_service_loop_with_wake, run_sim_attach_client_loop,
    run_sim_attach_client_loop_with_wake, ActionDispatchOutcome, AdapterMode, AssetUploadParams,
    DrawOutcome, DrawRequestParams, HwBroker, HwBrokerConfig, HwStatusResult, InjectOutcome,
    LeaseReleaseParams, LedOutcome, LedRequestParams, PermissionActionTaken, PermissionItem,
    PermissionsState, RequestPermissionMode, RequestPermissionOutcome, RequestPermissionParams,
    SimRequestParams, SimStatusResult, ToneOutcome, ToneRequestParams, ToneSnapshot,
    EVENT_TOPIC_INPUT_KEY, HW_SERVICE_ID, PERMISSION_WATCH_TTL_MS, STATE_KEY_DISPLAY_ACTIVE,
    STATE_KEY_PERMISSIONS,
};
pub use display_stream::{
    DisplayFrame, DisplayFrameSink, DisplayFrameSource, DisplayFrameStreamHub,
    InMemoryDisplayFrameStream, ShmDisplayFrameSink, ShmDisplayFrameSource,
    DISPLAY_FRAME_FLAG_STANDBY_HUD, DISPLAY_FRAME_PAYLOAD_BYTES, DISPLAY_FRAME_RGBA_BYTES,
    DISPLAY_STREAM_PURPOSE, EVENT_TOPIC_DISPLAY_FRAME, MAX_DISPLAY_STREAM_VIEWERS,
};
pub use cobs::{
    cobs_decode, cobs_encode, cobs_encoded_len, compute_asset_blake3, decode_audio_set_mute_cobs,
    decode_draw_packet_cobs, decode_tone_packet_cobs, encode_asset_begin_cobs,
    encode_asset_chunk_cobs, encode_asset_commit_cobs, encode_asset_upload_packets,
    encode_audio_set_mute_cobs, encode_audio_stop_cobs, encode_draw_batch_cobs,
    encode_tone_packet_cobs, terminal_packet_opcode, validate_terminal_packet_cobs,
    AssetUploadOutcome, PsramAsset, PsramAssetCache, TonePacket, BLAKE3_OUT_LEN,
    DEFAULT_PSRAM_BUDGET_BYTES, DEFAULT_TONE_DUTY, DEFAULT_TONE_VOLUME,
    MAX_ASSET_CHUNK_PAYLOAD_BYTES, MAX_COBS_PACKET_BYTES, MAX_TONE_DURATION_MS, MAX_TONE_DUTY,
    MAX_TONE_FREQ_HZ, MAX_TONE_VOLUME, MIN_TONE_DURATION_MS, MIN_TONE_DUTY, MIN_TONE_FREQ_HZ,
    OP_ASSET_BEGIN, OP_ASSET_CHUNK, OP_ASSET_COMMIT, OP_AUDIO_PLAY_CUE, OP_AUDIO_PLAY_TONE,
    OP_AUDIO_SET_MUTE, OP_AUDIO_SET_VOLUME, OP_AUDIO_STOP, OP_BLIT_ASSET, OP_CLEAR, OP_DRAW_RECT,
    OP_DRAW_TEXT, OP_FILL_RECT, OP_PRESENT, OP_SET_BRIGHTNESS, OP_TONE,
};
pub use error::HwError;
pub use framebuffer::{
    ensure_captures_dir, resolve_owo_home, write_atomic_0600, Rgb565Framebuffer, BURN_IN_OFFSETS,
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
    decode_pad_key_report, decode_pad_led_report, encode_pad_heartbeat_report,
    encode_pad_key_report, encode_pad_led_report, HidManagerSession, HidOpenError, LedCommand,
    LedMode, LedSlotState, PadActor, PadKey, PadKeyEvent, PadKeyReport, PadTransport,
    PermissionBackend, PermissionStatus, RealUsbPadTransport, RealUsbTerminalTransport,
    TerminalActor, TerminalSubmitOutcome, TerminalTransport, VirtualPadTransport,
    VirtualTerminalSnapshot, VirtualTerminalTransport, INPUT_MONITORING_PERMISSION_ID,
    INPUT_MONITORING_SETTINGS_URL, MAX_SETTLE_QUEUE_PACKETS, MIN_FRAME_INTERVAL_MS,
    PAD_CHORD_WINDOW_MS, PAD_HEARTBEAT_INTERVAL_MS, PAD_HEARTBEAT_TIMEOUT_MS, PAD_LED_COUNT,
    PAD_LED_MASK_ALL, RAW_HID_OP_LED, RAW_HID_REPORT_LEN, RAW_HID_USAGE_PAGE, USB_SETTLE_DELAY_MS,
    USB_VID_OWO_PAD, USB_VID_OWO_TERMINAL,
};
