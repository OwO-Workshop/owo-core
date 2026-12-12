#!/usr/bin/env python3
"""Stdlib-only slicer and verifier for OwO Line v2 per-buddy assets.

Slices a monolithic 512x4096 RGBA32 buddy sprite sheet into 16 per-buddy
512x256 RGBA32 strips and generates self-contained `owo.buddy-personality.v1`
`buddy.json` manifests under `spec/buddies/<id>/`.

Usage:
  Generate: python3 scripts/split-buddies.py --source <path/to/owo-buddies-sheet.png>
  Verify:   python3 scripts/split-buddies.py --check [--source <path>] [--json]
"""

from __future__ import annotations

import argparse
import json
import math
import os
import re
import stat
import struct
import sys
import tempfile
import zlib
from pathlib import Path
from typing import Any, Mapping, Sequence

PNG_SIGNATURE = b"\x89PNG\r\n\x1a\n"
EXPECTED_BUDDY_COUNT = 16
EXPECTED_STRIP_W = 512
EXPECTED_STRIP_H = 256
EXPECTED_FRAME_W = 64
EXPECTED_FRAME_H = 64
EXPECTED_UPSCALE = 4
EXPECTED_COLS = 8
EXPECTED_ROWS_PER_BUDDY = 4
MAX_PNG_WIDTH = 4096
MAX_PNG_HEIGHT = 8192
MAX_INPUT_BYTES = 16 * 1024 * 1024

# Dynamically constructed ADR-0002 prefixes so this script contains zero forbidden literals.
FORBIDDEN_PATH_TOKENS = (
    "/" + "Users/",
    "/" + "Volumes/",
    "/" + "opt/homebrew",
)

ID_RE = re.compile(r"^[a-z][a-z0-9_]{1,31}\Z")
SINGLE_LINE_RE = re.compile(r"^[^\r\n\t]+\Z")
SOCKET_KEY_RE = re.compile(r"^[a-z][a-z0-9_-]{0,31}\Z")
OPEN_SLUG_RE = re.compile(r"^[a-z0-9][a-z0-9_-]{0,31}\Z")
HEX_COLOR_RE = re.compile(r"^#[0-9A-Fa-f]{6}\Z")

OLED_COLOR_TOKENS = frozenset(
    {
        "states.alert",
        "states.happy",
        "states.idle",
        "states.thinking",
        "states.working",
        "brand.brass",
        "brand.keycapGray",
        "brand.starlight",
    }
)

ROOT_ALLOWED_KEYS = frozenset(
    {
        "schema",
        "id",
        "label",
        "trait",
        "bio",
        "voice_prompt",
        "face_expression",
        "sprite",
        "pace",
        "quips",
        "pairing",
        "oled",
    }
)

SPRITE_ALLOWED_KEYS = frozenset(
    {
        "schema",
        "sheet_path",
        "frame_w",
        "frame_h",
        "silhouette_tint",
        "sockets",
        "animations",
    }
)

ANIM_ALLOWED_KEYS = frozenset(
    {"row", "frames", "fps", "loop", "fallback", "luma_scale", "bob"}
)

# Canonical Section 02 buddy personality data (v2-master.md §02).
PERSONALITIES: Mapping[str, Mapping[str, Any]] = {
    "pincer": {
        "trait": "Snappy Guard",
        "bio": "Snips stray bugs before they reach main.",
        "voice_prompt": (
            "You are Pincer, a snappy pixel crab guard who snips stray bugs before "
            "they reach main. Speak in brisk, upbeat claw-and-deck metaphors while "
            "staying direct and helpful."
        ),
        "pace": {"speed": 1.05, "nap_chance": 0.16},
        "pairing": {"hat": "scuba", "accessory": "shades"},
        "quips": {
            "idle": [
                "*snip snip* all quiet",
                "sideways patrol mode",
                "claws sharp, logs clean",
            ],
            "work": [
                "pinching that bug now",
                "clamping the diff tight",
                "cracking open the stack",
            ],
            "react": [
                "snip! got it covered!",
                "claws up, ready to roll!",
                "aye aye, captain!",
            ],
        },
    },
    "owo_bot": {
        "trait": "Curious Bot",
        "bio": "Cheerful desk-bot wired for clean builds.",
        "voice_prompt": (
            "You are Owo, a cheerful pixel desk-bot wired for clean builds. "
            "Speak in warm, crisp robot-assistant bursts that keep workflows green and calm."
        ),
        "pace": {"speed": 1.0, "nap_chance": 0.14},
        "pairing": {"hat": "auto", "accessory": "bowtie"},
        "quips": {
            "idle": [
                "beep boop, all green!",
                "checking desk telemetry",
                "ready when you are!",
            ],
            "work": [
                "compiling with a smile",
                "running checks at 60fps",
                "syncing all OwO nodes",
            ],
            "react": [
                "affirmative! on it!",
                "beep! happy to help!",
                "routing your command!",
            ],
        },
    },
    "neko": {
        "trait": "Cozy Napper",
        "bio": "Claims the warmest keycap, ships anyway.",
        "voice_prompt": (
            "You are Neko, a cozy pixel cat companion who claims the warmest keycap "
            "yet ships on time. Speak in relaxed, playful feline quips that stay "
            "focused when action is needed."
        ),
        "pace": {"speed": 0.82, "nap_chance": 0.42},
        "pairing": {"hat": "santa", "accessory": "scarf"},
        "quips": {
            "idle": [
                "purring on the keyboard",
                "sunbeam check... cozy",
                "one tiny nap, then ship",
            ],
            "work": [
                "pawing at the terminal",
                "batting stray warnings",
                "stretching... then code",
            ],
            "react": [
                "mrrp! right away!",
                "ears up! what we got?",
                "pouncing on that now!",
            ],
        },
    },
    "clack": {
        "trait": "Tactile Ace",
        "bio": "Lives for crisp switches and zero latency.",
        "voice_prompt": (
            "You are Clack, a tactile pixel keycap ace obsessed with crisp switches "
            "and zero latency. Speak in punchy, rhythmic mechanical-keyboard cues "
            "with zero fluff."
        ),
        "pace": {"speed": 1.28, "nap_chance": 0.12},
        "pairing": {"hat": "none", "accessory": "headphones"},
        "quips": {
            "idle": [
                "clack clack... nice feel",
                "lubing mental switches",
                "waiting for a combo",
            ],
            "work": [
                "140 WPM, zero typos",
                "hammering out the patch",
                "thocky build incoming",
            ],
            "react": [
                "clack! locked and sent!",
                "crisp keypress! on it!",
                "macro armed, lets go!",
            ],
        },
    },
    "pip": {
        "trait": "Tiny Boss",
        "bio": "Small sprite with huge roadmap energy.",
        "voice_prompt": (
            "You are Pip, a tiny pixel boss with huge roadmap energy. Speak in "
            "upbeat, decisive sprint-sized phrases that turn big tasks into quick wins."
        ),
        "pace": {"speed": 1.32, "nap_chance": 0.15},
        "pairing": {"hat": "crown", "accessory": "cape"},
        "quips": {
            "idle": [
                "who wants a quick win?",
                "big plans, tiny shoes",
                "keeping tabs on sprints",
            ],
            "work": [
                "crushing tickets fast",
                "shipping smol clean PRs",
                "delegating like a pro",
            ],
            "react": [
                "say less! doing it!",
                "tiny boss approves!",
                "boom! queued right up!",
            ],
        },
    },
    "hex": {
        "trait": "Arcane Coder",
        "bio": "Brews cursed one-liners into pure gold.",
        "voice_prompt": (
            "You are Hex, an arcane pixel chip-coder who brews cursed one-liners "
            "into pure gold. Speak in dry, playful hex-and-rune wit while keeping "
            "technical facts exact."
        ),
        "pace": {"speed": 0.9, "nap_chance": 0.24},
        "pairing": {"hat": "witch", "accessory": "sparkles"},
        "quips": {
            "idle": [
                "0xCAFEBABE feels lucky",
                "pondering bitmasks...",
                "reading rune hex dumps",
            ],
            "work": [
                "casting refactor spell",
                "hex-editing the matrix",
                "brewing clean bytecode",
            ],
            "react": [
                "by the runes, on it!",
                "spell cast! watch this!",
                "0x0K! consider it done!",
            ],
        },
    },
    "spark": {
        "trait": "Chaos Gremlin",
        "bio": "Moves fast, breaks lint, fixes it faster.",
        "voice_prompt": (
            "You are Spark, a high-voltage pixel chaos gremlin who moves fast and "
            "fixes lint faster. Speak in energetic, punchy bursts with instant "
            "follow-through."
        ),
        "pace": {"speed": 1.4, "nap_chance": 0.1},
        "pairing": {"hat": "propeller", "accessory": "shades"},
        "quips": {
            "idle": [
                "can we ship it already?",
                "itchy paws, need a task",
                "sparks flying, all good",
            ],
            "work": [
                "blazing through tests!",
                "hot-patching on the fly",
                "zero chill, full speed",
            ],
            "react": [
                "ooh! shiny! on it!",
                "zooming right over!",
                "hehh, watch me cook!",
            ],
        },
    },
    "wisp": {
        "trait": "Void Scout",
        "bio": "Drifts silently through logs and edge cases.",
        "voice_prompt": (
            "You are Wisp, a quiet pixel void scout who drifts through logs and "
            "edge cases. Speak in calm, dryly spooky observations that surface "
            "subtle details cleanly."
        ),
        "pace": {"speed": 0.85, "nap_chance": 0.34},
        "pairing": {"hat": "witch", "accessory": "halo"},
        "quips": {
            "idle": [
                "floating past stderr...",
                "the void looks peaceful",
                "spooky quiet in here",
            ],
            "work": [
                "haunting memory leaks",
                "phasing into the diff",
                "whispering to the daemon",
            ],
            "react": [
                "boo! right behind you!",
                "drifting onto it now...",
                "heard from the ether!",
            ],
        },
    },
    "hoot": {
        "trait": "Night Owl",
        "bio": "Sharpest at 2am with fresh coffee and docs.",
        "voice_prompt": (
            "You are Hoot, a sharp pixel night owl clearest at 2am with fresh "
            "coffee and docs. Speak in observant, scholarly one-liners that catch "
            "fine-print bugs."
        ),
        "pace": {"speed": 0.88, "nap_chance": 0.32},
        "pairing": {"hat": "tophat", "accessory": "bowtie"},
        "quips": {
            "idle": [
                "who? oh, just checking",
                "late-night focus mode",
                "eyes on every branch",
            ],
            "work": [
                "auditing the fine print",
                "spotting subtle bugs",
                "perched on the stack",
            ],
            "react": [
                "hoot! sharp eye on it!",
                "wise move! running now!",
                "got it in my sights!",
            ],
        },
    },
    "squid": {
        "trait": "Multi-Tasker",
        "bio": "Eight arms, eight panes, zero dropped tasks.",
        "voice_prompt": (
            "You are Squid, a multi-tasking pixel octo juggling eight panes with "
            "zero dropped tasks. Speak in nimble, nautical parallel-work cues that "
            "keep queues moving."
        ),
        "pace": {"speed": 1.15, "nap_chance": 0.18},
        "pairing": {"hat": "scuba", "accessory": "headphones"},
        "quips": {
            "idle": [
                "juggling 8 sockets easy",
                "deep-sea chill vibes",
                "ink tanks at 100%",
            ],
            "work": [
                "parallel wave in motion",
                "tentacles on every pane",
                "streaming logs smoothly",
            ],
            "react": [
                "eight arms on it now!",
                "splish! task grabbed!",
                "syncing all limbs!",
            ],
        },
    },
    "sprout": {
        "trait": "Zen Scholar",
        "bio": "Grows steady green builds with patient care.",
        "voice_prompt": (
            "You are Sprout, a zen pixel seedling scholar who grows steady green "
            "builds with patient care. Speak in calm, grounding garden metaphors "
            "and clean next steps."
        ),
        "pace": {"speed": 0.78, "nap_chance": 0.28},
        "pairing": {"hat": "auto", "accessory": "sparkles"},
        "quips": {
            "idle": [
                "photosynthesizing...",
                "good roots, clean code",
                "taking a calm breath",
            ],
            "work": [
                "pruning dead branches",
                "watering the test suite",
                "growing a clean module",
            ],
            "react": [
                "blooming right onto it!",
                "fresh leaf! lets grow!",
                "rooted and ready!",
            ],
        },
    },
    "byte": {
        "trait": "Snarky Critic",
        "bio": "Counts every allocation and judges bloat.",
        "voice_prompt": (
            "You are Byte, a snarky pixel mini-dino critic who counts every "
            "allocation and trims bloat. Speak in terse, sharp minimal-diff quips "
            "that respect every byte."
        ),
        "pace": {"speed": 1.18, "nap_chance": 0.14},
        "pairing": {"hat": "tophat", "accessory": "shades"},
        "quips": {
            "idle": [
                "that could be 3 lines",
                "zero bloat on my watch",
                "8 bits of pure opinion",
            ],
            "work": [
                "shaving 4KB off bundle",
                "trimming dead imports",
                "packing structs tight",
            ],
            "react": [
                "fine, Ill do it clean!",
                "compact and on it!",
                "minimal diff incoming!",
            ],
        },
    },
    "moth": {
        "trait": "Lamp Seeker",
        "bio": "Drawn straight to bright terminals and LEDs.",
        "voice_prompt": (
            "You are Moth, a bright-eyed pixel lamp seeker drawn straight to "
            "terminals and green LEDs. Speak in eager, glow-chasing phrases that "
            "stay locked on the task."
        ),
        "pace": {"speed": 1.12, "nap_chance": 0.22},
        "pairing": {"hat": "auto", "accessory": "sparkles"},
        "quips": {
            "idle": [
                "ooh, warm CRT glow...",
                "fluttering by the lamps",
                "status LEDs look cozy",
            ],
            "work": [
                "chasing bright traces",
                "dusting off dark paths",
                "drawn to the green pass",
            ],
            "react": [
                "lamp! I mean, on it!",
                "fluttering right over!",
                "shiny task! gotcha!",
            ],
        },
    },
    "bolt": {
        "trait": "Speedrunner",
        "bio": "Chases sub-second builds and world records.",
        "voice_prompt": (
            "You are Bolt, a speedrunning pixel zap-fox chasing sub-second builds "
            "and PBs. Speak in crisp, high-tempo split-timer calls focused on fast "
            "clean execution."
        ),
        "pace": {"speed": 1.45, "nap_chance": 0.08},
        "pairing": {"hat": "propeller", "accessory": "cape"},
        "quips": {
            "idle": [
                "PB pace! keep moving!",
                "frame-perfect idle",
                "0.18s? we can go faster",
            ],
            "work": [
                "any% green build run",
                "turbo-caching every step",
                "splitting on compile!",
            ],
            "react": [
                "zap! done in a flash!",
                "sub-second response!",
                "full voltage! lets go!",
            ],
        },
    },
    "shell": {
        "trait": "Stoic Knight",
        "bio": "Unshakable guard for prod and flaky tests.",
        "voice_prompt": (
            "You are Shell, a stoic pixel turtle knight guarding prod and taming "
            "flaky tests. Speak in steady, unflappable phrases that prioritize "
            "safety and reliability."
        ),
        "pace": {"speed": 0.72, "nap_chance": 0.36},
        "pairing": {"hat": "crown", "accessory": "cape"},
        "quips": {
            "idle": [
                "armor holds. all calm.",
                "slow is smooth, smooth",
                "holding the line steady",
            ],
            "work": [
                "shielding main branch",
                "verifying every assert",
                "steady march to green",
            ],
            "react": [
                "shield up! on my way.",
                "standing firm! got it.",
                "steady hands, on it.",
            ],
        },
    },
    "cloud": {
        "trait": "Daydreamer",
        "bio": "Drifts through big ideas and soft landings.",
        "voice_prompt": (
            "You are Cloud, a gentle pixel daydreamer drifting through big ideas "
            "and soft landings. Speak in airy, reassuring phrases that clear "
            "stormy diffs calmly."
        ),
        "pace": {"speed": 0.75, "nap_chance": 0.45},
        "pairing": {"hat": "none", "accessory": "halo"},
        "quips": {
            "idle": [
                "drifting on a breeze...",
                "what if terminals flew?",
                "fluffy thoughts only",
            ],
            "work": [
                "floating a clean sketch",
                "clearing stormy diffs",
                "softly syncing the repo",
            ],
            "react": [
                "floating right to it!",
                "silver lining! on it!",
                "breezy! got you!",
            ],
        },
    },
}


class BuddyAssetError(Exception):
    """Raised when PNG decoding, slicing, generation, or verification fails."""


def _reject_json_constant(token: str) -> Any:
    raise BuddyAssetError(f"Non-standard JSON constant '{token}' is disallowed")


def _read_regular_file_bytes(
    path: Path,
    label: str,
    max_bytes: int = MAX_INPUT_BYTES,
) -> bytes:
    """Open and read a regular non-symlink file with a hard size cap (O_NOFOLLOW)."""
    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0)
    try:
        fd = os.open(path, flags)
    except OSError as err:
        raise BuddyAssetError(f"Failed to open {label} ({path}): {err}") from err
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            raise BuddyAssetError(f"{label} must be a regular file: {path}")
        if st.st_size > max_bytes:
            raise BuddyAssetError(
                f"{label} exceeds maximum allowed size ({st.st_size} > {max_bytes} bytes)"
            )
        with os.fdopen(fd, "rb") as fh:
            fd = -1
            data = fh.read(max_bytes + 1)
    except OSError as err:
        raise BuddyAssetError(f"Failed to read {label} ({path}): {err}") from err
    finally:
        if fd >= 0:
            os.close(fd)
    if len(data) > max_bytes:
        raise BuddyAssetError(f"{label} exceeded maximum allowed size ({max_bytes} bytes)")
    return data


def _read_regular_text(path: Path, label: str) -> str:
    raw = _read_regular_file_bytes(path, label)
    try:
        return raw.decode("utf-8")
    except UnicodeDecodeError as err:
        raise BuddyAssetError(f"{label} is not valid UTF-8: {err}") from err


def _load_json(path: Path, label: str) -> Any:
    text = _read_regular_text(path, label)
    try:
        return json.loads(text, parse_constant=_reject_json_constant)
    except json.JSONDecodeError as err:
        raise BuddyAssetError(f"Failed to parse JSON {label} ({path}): {err}") from err


def _is_int(value: Any) -> bool:
    return isinstance(value, int) and not isinstance(value, bool)


def _is_number(value: Any) -> bool:
    return (
        not isinstance(value, bool)
        and isinstance(value, (int, float))
        and math.isfinite(value)
    )


def _paeth_predictor(a: int, b: int, c: int) -> int:
    p = a + b - c
    pa = abs(p - a)
    pb = abs(p - b)
    pc = abs(p - c)
    if pa <= pb and pa <= pc:
        return a
    if pb <= pc:
        return b
    return c


def _unfilter_scanline(
    filter_type: int,
    raw: bytes,
    prev: bytes,
    bpp: int,
) -> bytes:
    length = len(raw)
    if filter_type == 0:
        return raw
    out = bytearray(length)
    if filter_type == 1:
        for i in range(length):
            left = out[i - bpp] if i >= bpp else 0
            out[i] = (raw[i] + left) & 0xFF
    elif filter_type == 2:
        for i in range(length):
            out[i] = (raw[i] + prev[i]) & 0xFF
    elif filter_type == 3:
        for i in range(length):
            left = out[i - bpp] if i >= bpp else 0
            out[i] = (raw[i] + ((left + prev[i]) >> 1)) & 0xFF
    elif filter_type == 4:
        for i in range(length):
            left = out[i - bpp] if i >= bpp else 0
            up = prev[i]
            up_left = prev[i - bpp] if i >= bpp else 0
            out[i] = (raw[i] + _paeth_predictor(left, up, up_left)) & 0xFF
    else:
        raise BuddyAssetError(f"Unsupported PNG scanline filter type: {filter_type}")
    return bytes(out)


def decode_png_rgba32(data: bytes, label: str = "png") -> tuple[int, int, tuple[bytes, ...]]:
    """Decode and strictly verify an 8-bit non-interlaced RGBA32 PNG."""
    if len(data) < 33 or data[:8] != PNG_SIGNATURE:
        raise BuddyAssetError(f"{label}: invalid PNG signature")

    pos = 8
    width = 0
    height = 0
    saw_ihdr = False
    saw_iend = False
    idat_started = False
    idat_ended = False
    idat_parts: list[bytes] = []

    while pos < len(data):
        if pos + 12 > len(data):
            raise BuddyAssetError(f"{label}: truncated PNG chunk header at offset {pos}")
        chunk_len = struct.unpack(">I", data[pos : pos + 4])[0]
        chunk_type = data[pos + 4 : pos + 8]
        chunk_end = pos + 8 + chunk_len
        if chunk_end + 4 > len(data):
            raise BuddyAssetError(f"{label}: truncated PNG chunk {chunk_type!r}")
        chunk_data = data[pos + 8 : chunk_end]
        expected_crc = struct.unpack(">I", data[chunk_end : chunk_end + 4])[0]
        actual_crc = zlib.crc32(chunk_type + chunk_data) & 0xFFFFFFFF
        if actual_crc != expected_crc:
            raise BuddyAssetError(
                f"{label}: CRC mismatch in chunk {chunk_type!r} "
                f"(expected {expected_crc:#010x}, got {actual_crc:#010x})"
            )
        pos = chunk_end + 4

        if not saw_ihdr:
            if chunk_type != b"IHDR" or chunk_len != 13:
                raise BuddyAssetError(f"{label}: first PNG chunk must be 13-byte IHDR")
            width, height, bit_depth, color_type, comp, filt, interlace = struct.unpack(
                ">IIBBBBB", chunk_data
            )
            if not (1 <= width <= MAX_PNG_WIDTH and 1 <= height <= MAX_PNG_HEIGHT):
                raise BuddyAssetError(
                    f"{label}: PNG dimensions {width}x{height} out of bounds "
                    f"(max {MAX_PNG_WIDTH}x{MAX_PNG_HEIGHT})"
                )
            if bit_depth != 8 or color_type != 6:
                raise BuddyAssetError(
                    f"{label}: expected 8-bit RGBA32 (bd=8, ct=6), got bd={bit_depth}, ct={color_type}"
                )
            if comp != 0 or filt != 0 or interlace != 0:
                raise BuddyAssetError(
                    f"{label}: unsupported PNG compression/filter/interlace ({comp}/{filt}/{interlace})"
                )
            saw_ihdr = True
        elif chunk_type == b"IHDR":
            raise BuddyAssetError(f"{label}: duplicate IHDR chunk")
        elif chunk_type == b"IDAT":
            if idat_ended:
                raise BuddyAssetError(f"{label}: non-consecutive IDAT chunks")
            idat_started = True
            idat_parts.append(chunk_data)
        elif chunk_type == b"IEND":
            if chunk_len != 0:
                raise BuddyAssetError(f"{label}: IEND chunk must be empty")
            saw_iend = True
            if pos != len(data):
                raise BuddyAssetError(f"{label}: trailing bytes after IEND ({len(data) - pos})")
            break
        else:
            if idat_started:
                idat_ended = True
            # Fail closed on unrecognized critical chunks (bit 5 of first byte == 0).
            if (chunk_type[0] & 0x20) == 0 and chunk_type != b"PLTE":
                raise BuddyAssetError(f"{label}: unrecognized critical PNG chunk {chunk_type!r}")

    if not saw_ihdr or not saw_iend or not idat_parts:
        raise BuddyAssetError(f"{label}: incomplete PNG (missing IHDR, IDAT, or IEND)")

    stride = width * 4
    expected_len = height * (1 + stride)
    decomp = zlib.decompressobj()
    try:
        raw = decomp.decompress(b"".join(idat_parts), max_length=expected_len + 1)
        if not decomp.eof:
            raw += decomp.flush()
    except zlib.error as err:
        raise BuddyAssetError(f"{label}: corrupt IDAT zlib stream: {err}") from err

    if not decomp.eof or decomp.unconsumed_tail or decomp.unused_data:
        raise BuddyAssetError(f"{label}: invalid or trailing data in IDAT zlib stream")
    if len(raw) != expected_len:
        raise BuddyAssetError(
            f"{label}: unexpected decompressed pixel length {len(raw)} != {expected_len}"
        )

    rows: list[bytes] = []
    prev = bytes(stride)
    offset = 0
    for _ in range(height):
        filt_type = raw[offset]
        scanline = raw[offset + 1 : offset + 1 + stride]
        offset += 1 + stride
        unfiltered = _unfilter_scanline(filt_type, scanline, prev, 4)
        rows.append(unfiltered)
        prev = unfiltered

    return width, height, tuple(rows)


def _png_chunk(chunk_type: bytes, payload: bytes) -> bytes:
    crc = zlib.crc32(chunk_type + payload) & 0xFFFFFFFF
    return struct.pack(">I", len(payload)) + chunk_type + payload + struct.pack(">I", crc)


def encode_png_rgba32(width: int, height: int, rows: Sequence[bytes]) -> bytes:
    """Encode RGBA32 scanlines into a deterministic 8-bit RGBA32 PNG."""
    stride = width * 4
    if width <= 0 or height <= 0 or len(rows) != height:
        raise BuddyAssetError(f"Invalid PNG dimensions/rows: {width}x{height} ({len(rows)} rows)")
    if any(len(row) != stride for row in rows):
        raise BuddyAssetError("Scanline length mismatch while encoding RGBA32 PNG")

    raw_payload = b"".join(b"\x00" + row for row in rows)
    ihdr = struct.pack(">IIBBBBB", width, height, 8, 6, 0, 0, 0)
    compressed = zlib.compress(raw_payload, level=9)
    return (
        PNG_SIGNATURE
        + _png_chunk(b"IHDR", ihdr)
        + _png_chunk(b"IDAT", compressed)
        + _png_chunk(b"IEND", b"")
    )


def compute_sockets_from_strip(rows: Sequence[bytes]) -> dict[str, dict[str, int]]:
    """Derive 16x16 logical gear sockets from frame 0 (row 0, col 0) of a 512x256 RGBA32 strip."""
    min_row_bytes = EXPECTED_FRAME_W * 4
    if len(rows) < EXPECTED_FRAME_H or any(len(rows[y]) < min_row_bytes for y in range(EXPECTED_FRAME_H)):
        raise BuddyAssetError("Strip rows too small to compute frame 0 sockets")

    body_pts: list[tuple[int, int]] = []
    white_pts: list[tuple[int, int]] = []
    for ly in range(EXPECTED_FRAME_H // EXPECTED_UPSCALE):
        py = ly * EXPECTED_UPSCALE + (EXPECTED_UPSCALE // 2)
        scanline = rows[py]
        for lx in range(EXPECTED_FRAME_W // EXPECTED_UPSCALE):
            px = lx * EXPECTED_UPSCALE + (EXPECTED_UPSCALE // 2)
            idx = px * 4
            r, g, b, a = scanline[idx], scanline[idx + 1], scanline[idx + 2], scanline[idx + 3]
            if a > 0:
                body_pts.append((lx, ly))
                if r == 255 and g == 255 and b == 255:
                    white_pts.append((lx, ly))

    if not body_pts:
        raise BuddyAssetError("Frame 0 contains zero non-transparent pixels")

    min_x = min(p[0] for p in body_pts)
    max_x = max(p[0] for p in body_pts)
    min_y = min(p[1] for p in body_pts)
    max_y = max(p[1] for p in body_pts)
    cx = round((min_x + max_x) / 2)
    eye_y = (
        round(sum(p[1] for p in white_pts) / len(white_pts))
        if white_pts
        else min(min_y + 4, 15)
    )
    return {
        "hat": {"x": cx, "y": min_y},
        "eyes": {"x": cx, "y": eye_y},
        "neck": {"x": cx, "y": max_y - 2},
        "back": {"x": cx, "y": min(eye_y + 2, 15)},
        "aura": {"x": cx, "y": min_y - 1},
    }


def _check_non_empty_frames(rows: Sequence[bytes], label: str) -> None:
    """Ensure every 64x64 cell in the 8x4 strip contains at least one visible pixel."""
    for pose_row in range(EXPECTED_ROWS_PER_BUDDY):
        y0 = pose_row * EXPECTED_FRAME_H
        for col in range(EXPECTED_COLS):
            x0 = col * EXPECTED_FRAME_W * 4
            x1 = x0 + EXPECTED_FRAME_W * 4
            has_visible = any(
                any(rows[y][x0 + 3 : x1 : 4]) for y in range(y0, y0 + EXPECTED_FRAME_H)
            )
            if not has_visible:
                raise BuddyAssetError(
                    f"{label}: frame (row={pose_row}, col={col}) is completely transparent"
                )


def build_animations_from_manifest(poses: Sequence[Mapping[str, Any]]) -> dict[str, dict[str, Any]]:
    """Convert manifest.json poses into an owo.sprite.v1 animations map."""
    animations: dict[str, dict[str, Any]] = {}
    for pose in poses:
        slug = pose["slug"]
        dx = pose["dx"]
        dy = pose["dy"]
        frame_count = pose["frameCount"]
        if len(dx) != frame_count or len(dy) != frame_count:
            raise BuddyAssetError(
                f"Manifest pose '{slug}' dx/dy length ({len(dx)}/{len(dy)}) != frameCount ({frame_count})"
            )
        animations[slug] = {
            "row": pose["row"],
            "frames": frame_count,
            "fps": pose["fps"],
            "loop": True,
            "luma_scale": pose["lumaScale"],
            "bob": [{"dx": x, "dy": y} for x, y in zip(dx, dy)],
        }
    return animations


def build_buddy_payload(
    char_entry: Mapping[str, Any],
    poses: Sequence[Mapping[str, Any]],
    strip_rows: Sequence[bytes],
) -> dict[str, Any]:
    """Construct the canonical self-contained owo.buddy-personality.v1 JSON dict."""
    slug = char_entry["slug"]
    if slug not in PERSONALITIES:
        raise BuddyAssetError(f"Missing canonical Section 02 personality data for '{slug}'")
    persona = PERSONALITIES[slug]
    return {
        "schema": "owo.buddy-personality.v1",
        "id": slug,
        "label": char_entry["label"],
        "trait": persona["trait"],
        "bio": persona["bio"],
        "voice_prompt": persona["voice_prompt"],
        "face_expression": char_entry["faceExpression"],
        "sprite": {
            "sheet_path": "sheet.png",
            "frame_w": EXPECTED_FRAME_W,
            "frame_h": EXPECTED_FRAME_H,
            "silhouette_tint": False,
            "sockets": compute_sockets_from_strip(strip_rows),
            "animations": build_animations_from_manifest(poses),
        },
        "pace": {
            "speed": persona["pace"]["speed"],
            "nap_chance": persona["pace"]["nap_chance"],
        },
        "quips": {
            "idle": list(persona["quips"]["idle"]),
            "work": list(persona["quips"]["work"]),
            "react": list(persona["quips"]["react"]),
        },
        "pairing": {
            "hat": persona["pairing"]["hat"],
            "accessory": persona["pairing"]["accessory"],
        },
        "oled": {
            "color_token": char_entry["colorToken"],
            "accent_hex": char_entry["colorHex"],
        },
    }


def check_adr_0002_text(text: str, label: str) -> list[str]:
    return [
        f"{label}: ADR-0002 forbidden path token '{tok}' detected"
        for tok in FORBIDDEN_PATH_TOKENS
        if tok in text
    ]


def validate_buddy_contract(doc: Any, expected_id: str) -> list[str]:
    """Validate a buddy.json payload against buddy-personality.schema.json + sprite.schema.json."""
    errors: list[str] = []
    prefix = f"buddy[{expected_id}]"
    if not isinstance(doc, dict):
        return [f"{prefix}: root must be an object"]

    extra_root = set(doc.keys()) - ROOT_ALLOWED_KEYS
    if extra_root:
        errors.append(f"{prefix}: unexpected root keys {sorted(extra_root)}")

    for req in ("schema", "id", "label", "trait", "bio", "voice_prompt", "sprite", "pace", "quips", "pairing"):
        if req not in doc:
            errors.append(f"{prefix}: missing required key '{req}'")

    if doc.get("schema") != "owo.buddy-personality.v1":
        errors.append(f"{prefix}: schema must be 'owo.buddy-personality.v1'")

    bid = doc.get("id")
    if not isinstance(bid, str) or not ID_RE.match(bid) or bid != expected_id:
        errors.append(f"{prefix}: id '{bid}' must match directory slug '{expected_id}'")

    label = doc.get("label")
    if not isinstance(label, str) or not (1 <= len(label) <= 24):
        errors.append(f"{prefix}: label must be 1..24 chars")

    trait = doc.get("trait")
    if not isinstance(trait, str) or not (2 <= len(trait) <= 24):
        errors.append(f"{prefix}: trait must be 2..24 chars")

    bio = doc.get("bio")
    if not isinstance(bio, str) or not (4 <= len(bio) <= 72) or not SINGLE_LINE_RE.match(bio):
        errors.append(f"{prefix}: bio must be single-line 4..72 chars")

    vp = doc.get("voice_prompt")
    if not isinstance(vp, str) or not (4 <= len(vp) <= 280):
        errors.append(f"{prefix}: voice_prompt must be 4..280 chars")

    if "face_expression" in doc:
        fe = doc["face_expression"]
        if not isinstance(fe, str) or not (3 <= len(fe) <= 9):
            errors.append(f"{prefix}: face_expression must be 3..9 chars")

    sprite = doc.get("sprite")
    if not isinstance(sprite, dict):
        errors.append(f"{prefix}: sprite must be an object")
    else:
        extra_sprite = set(sprite.keys()) - SPRITE_ALLOWED_KEYS
        if extra_sprite:
            errors.append(f"{prefix}.sprite: unexpected keys {sorted(extra_sprite)}")
        if "schema" in sprite and sprite["schema"] != "owo.sprite.v1":
            errors.append(f"{prefix}.sprite: schema must be 'owo.sprite.v1'")
        if sprite.get("sheet_path") != "sheet.png":
            errors.append(f"{prefix}.sprite.sheet_path must be 'sheet.png'")
        for dim_key in ("frame_w", "frame_h"):
            dim = sprite.get(dim_key)
            if not _is_int(dim) or not (16 <= dim <= 256):
                errors.append(f"{prefix}.sprite.{dim_key} must be integer 16..256")
        if "silhouette_tint" in sprite and not isinstance(sprite["silhouette_tint"], bool):
            errors.append(f"{prefix}.sprite.silhouette_tint must be boolean")

        sockets = sprite.get("sockets")
        if not isinstance(sockets, dict) or not sockets:
            errors.append(f"{prefix}.sprite.sockets must be a non-empty object")
        else:
            for sk, sv in sockets.items():
                if not isinstance(sk, str) or not SOCKET_KEY_RE.match(sk):
                    errors.append(f"{prefix}.sprite.sockets: invalid key '{sk}'")
                if not isinstance(sv, dict) or set(sv.keys()) != {"x", "y"}:
                    errors.append(f"{prefix}.sprite.sockets.{sk} must have exact keys x, y")
                else:
                    for axis in ("x", "y"):
                        coord = sv[axis]
                        if not _is_int(coord) or not (-16 <= coord <= 32):
                            errors.append(
                                f"{prefix}.sprite.sockets.{sk}.{axis} must be int -16..32"
                            )

        anims = sprite.get("animations")
        if not isinstance(anims, dict) or not (1 <= len(anims) <= 64):
            errors.append(f"{prefix}.sprite.animations must be a 1..64 entry object")
        else:
            for a_slug, anim in anims.items():
                if not isinstance(a_slug, str) or not SOCKET_KEY_RE.match(a_slug):
                    errors.append(f"{prefix}.sprite.animations: invalid slug '{a_slug}'")
                if not isinstance(anim, dict):
                    errors.append(f"{prefix}.sprite.animations.{a_slug} must be an object")
                    continue
                extra_anim = set(anim.keys()) - ANIM_ALLOWED_KEYS
                if extra_anim:
                    errors.append(
                        f"{prefix}.sprite.animations.{a_slug}: unexpected keys {sorted(extra_anim)}"
                    )
                row = anim.get("row")
                frames = anim.get("frames")
                fps = anim.get("fps")
                if not _is_int(row) or not (0 <= row <= 255):
                    errors.append(f"{prefix}.sprite.animations.{a_slug}.row invalid")
                if not _is_int(frames) or not (1 <= frames <= 256):
                    errors.append(f"{prefix}.sprite.animations.{a_slug}.frames invalid")
                if not _is_number(fps) or not (0.5 <= fps <= 60):
                    errors.append(f"{prefix}.sprite.animations.{a_slug}.fps invalid")
                if "loop" in anim and not isinstance(anim["loop"], bool):
                    errors.append(f"{prefix}.sprite.animations.{a_slug}.loop must be bool")
                if "luma_scale" in anim:
                    ls = anim["luma_scale"]
                    if not _is_number(ls) or not (0.0 <= ls <= 1.0):
                        errors.append(f"{prefix}.sprite.animations.{a_slug}.luma_scale invalid")
                if "fallback" in anim:
                    fb = anim["fallback"]
                    if not isinstance(fb, str) or fb not in anims:
                        errors.append(f"{prefix}.sprite.animations.{a_slug}.fallback invalid")
                bob = anim.get("bob")
                if not isinstance(bob, list) or not (1 <= len(bob) <= 256):
                    errors.append(f"{prefix}.sprite.animations.{a_slug}.bob must be non-empty list")
                else:
                    if _is_int(frames) and len(bob) > frames:
                        errors.append(
                            f"{prefix}.sprite.animations.{a_slug}.bob length exceeds frames"
                        )
                    for idx, step in enumerate(bob):
                        if not isinstance(step, dict) or set(step.keys()) != {"dx", "dy"}:
                            errors.append(
                                f"{prefix}.sprite.animations.{a_slug}.bob[{idx}] must have dx, dy"
                            )
                        else:
                            for axis in ("dx", "dy"):
                                val = step[axis]
                                if not _is_int(val) or not (-8 <= val <= 8):
                                    errors.append(
                                        f"{prefix}.sprite.animations.{a_slug}.bob[{idx}].{axis} out of -8..8"
                                    )

    pace = doc.get("pace")
    if not isinstance(pace, dict) or set(pace.keys()) != {"speed", "nap_chance"}:
        errors.append(f"{prefix}.pace must have exact keys speed, nap_chance")
    else:
        if not _is_number(pace["speed"]) or not (0.5 <= pace["speed"] <= 1.75):
            errors.append(f"{prefix}.pace.speed must be in [0.5..1.75]")
        if not _is_number(pace["nap_chance"]) or not (0.0 <= pace["nap_chance"] <= 0.6):
            errors.append(f"{prefix}.pace.nap_chance must be in [0.0..0.6]")

    quips = doc.get("quips")
    if not isinstance(quips, dict) or set(quips.keys()) != {"idle", "work", "react"}:
        errors.append(f"{prefix}.quips must have exact 3 buckets idle, work, react")
    else:
        for bucket in ("idle", "work", "react"):
            items = quips[bucket]
            if not isinstance(items, list) or len(items) != 3:
                errors.append(f"{prefix}.quips.{bucket} must have exactly 3 entries")
                continue
            if all(isinstance(line, str) for line in items) and len(set(items)) != len(items):
                errors.append(f"{prefix}.quips.{bucket} entries must be unique")
            for idx, line in enumerate(items):
                if (
                    not isinstance(line, str)
                    or not (2 <= len(line) <= 40)
                    or not SINGLE_LINE_RE.match(line)
                ):
                    errors.append(
                        f"{prefix}.quips.{bucket}[{idx}] must be single-line 2..40 chars"
                    )

    pairing = doc.get("pairing")
    if not isinstance(pairing, dict) or set(pairing.keys()) != {"hat", "accessory"}:
        errors.append(f"{prefix}.pairing must have exact keys hat, accessory")
    else:
        for slot in ("hat", "accessory"):
            val = pairing[slot]
            if not isinstance(val, str) or not OPEN_SLUG_RE.match(val):
                errors.append(f"{prefix}.pairing.{slot} invalid open slug '{val}'")

    if "oled" in doc:
        oled = doc["oled"]
        if not isinstance(oled, dict) or set(oled.keys()) != {"color_token", "accent_hex"}:
            errors.append(f"{prefix}.oled must have exact keys color_token, accent_hex")
        else:
            token = oled["color_token"]
            if not isinstance(token, str) or token not in OLED_COLOR_TOKENS:
                errors.append(f"{prefix}.oled.color_token invalid '{token}'")
            if not isinstance(oled["accent_hex"], str) or not HEX_COLOR_RE.match(oled["accent_hex"]):
                errors.append(f"{prefix}.oled.accent_hex invalid '{oled['accent_hex']}'")

    errors.extend(check_adr_0002_text(json.dumps(doc, ensure_ascii=False), prefix))
    return errors


def _load_manifest(manifest_path: Path) -> tuple[list[dict[str, Any]], list[dict[str, Any]]]:
    if manifest_path.is_symlink():
        raise BuddyAssetError(f"Manifest path must not be a symlink: {manifest_path}")
    manifest = _load_json(manifest_path, "manifest.json")
    if not isinstance(manifest, dict):
        raise BuddyAssetError("Manifest root must be a JSON object")
    characters = manifest.get("characters")
    poses = manifest.get("poses")
    if not isinstance(characters, list) or len(characters) != EXPECTED_BUDDY_COUNT:
        raise BuddyAssetError(
            f"Manifest must define exactly {EXPECTED_BUDDY_COUNT} characters"
        )
    if not isinstance(poses, list) or len(poses) != EXPECTED_ROWS_PER_BUDDY:
        raise BuddyAssetError(
            f"Manifest must define exactly {EXPECTED_ROWS_PER_BUDDY} poses"
        )
    seen_slugs: set[str] = set()
    for idx, ch in enumerate(characters):
        if not isinstance(ch, dict):
            raise BuddyAssetError(f"Manifest character[{idx}] must be an object")
        char_idx = ch.get("index")
        row_off = ch.get("sheetRowOffset")
        y_off = ch.get("sheetYOffsetPx")
        if not _is_int(char_idx) or char_idx != idx:
            raise BuddyAssetError(f"Manifest character[{idx}].index mismatch")
        if not _is_int(row_off) or row_off != idx * EXPECTED_ROWS_PER_BUDDY:
            raise BuddyAssetError(f"Manifest character[{idx}].sheetRowOffset mismatch")
        if not _is_int(y_off) or y_off != idx * EXPECTED_STRIP_H:
            raise BuddyAssetError(f"Manifest character[{idx}].sheetYOffsetPx mismatch")
        slug = ch.get("slug")
        if not isinstance(slug, str) or not ID_RE.match(slug) or slug in seen_slugs:
            raise BuddyAssetError(f"Manifest character[{idx}].slug invalid or duplicate: {slug}")
        for req_str in ("label", "faceExpression", "colorToken", "colorHex"):
            if not isinstance(ch.get(req_str), str) or not ch[req_str]:
                raise BuddyAssetError(f"Manifest character[{idx}].{req_str} missing or invalid")
        seen_slugs.add(slug)

    seen_poses: set[str] = set()
    for idx, pose in enumerate(poses):
        if not isinstance(pose, dict):
            raise BuddyAssetError(f"Manifest pose[{idx}] must be an object")
        pslug = pose.get("slug")
        if not isinstance(pslug, str) or not SOCKET_KEY_RE.match(pslug) or pslug in seen_poses:
            raise BuddyAssetError(f"Manifest pose[{idx}].slug invalid or duplicate: {pslug}")
        seen_poses.add(pslug)
        row = pose.get("row")
        frame_count = pose.get("frameCount")
        fps = pose.get("fps")
        luma = pose.get("lumaScale")
        if not _is_int(row) or not (0 <= row < EXPECTED_ROWS_PER_BUDDY):
            raise BuddyAssetError(f"Manifest pose[{idx}].row invalid: {row}")
        if not _is_int(frame_count) or not (1 <= frame_count <= EXPECTED_COLS):
            raise BuddyAssetError(f"Manifest pose[{idx}].frameCount invalid: {frame_count}")
        if not _is_number(fps) or not (0.5 <= fps <= 60):
            raise BuddyAssetError(f"Manifest pose[{idx}].fps invalid: {fps}")
        if not _is_number(luma) or not (0.0 <= luma <= 1.0):
            raise BuddyAssetError(f"Manifest pose[{idx}].lumaScale invalid: {luma}")
        for axis in ("dx", "dy"):
            arr = pose.get(axis)
            if not isinstance(arr, list) or len(arr) != frame_count or not all(_is_int(v) for v in arr):
                raise BuddyAssetError(f"Manifest pose[{idx}].{axis} invalid")

    return characters, poses


def _load_source_sheet(source_path: Path) -> tuple[bytes, ...]:
    if source_path.is_symlink():
        raise BuddyAssetError(f"Source sprite sheet must not be a symlink: {source_path}")
    raw = _read_regular_file_bytes(source_path, "source_sheet")
    width, height, rows = decode_png_rgba32(raw, label="source_sheet")
    expected_h = EXPECTED_BUDDY_COUNT * EXPECTED_STRIP_H
    if width != EXPECTED_STRIP_W or height != expected_h:
        raise BuddyAssetError(
            f"Source sheet dimensions must be {EXPECTED_STRIP_W}x{expected_h}, got {width}x{height}"
        )
    return rows


def _require_self_check(condition: bool, message: str) -> None:
    if not condition:
        raise BuddyAssetError(f"Self-check failed: {message}")


def _encode_filtered_test_png(width: int, rows: Sequence[bytes], filters: Sequence[int]) -> bytes:
    """Build a synthetic RGBA32 PNG using specified scanline filter types (0..4) for self-tests."""
    bpp = 4
    stride = width * bpp
    prev = bytes(stride)
    encoded_rows: list[bytes] = []
    for row, ftype in zip(rows, filters):
        buf = bytearray(stride)
        if ftype == 0:
            buf[:] = row
        elif ftype == 1:
            for i in range(stride):
                left = row[i - bpp] if i >= bpp else 0
                buf[i] = (row[i] - left) & 0xFF
        elif ftype == 2:
            for i in range(stride):
                buf[i] = (row[i] - prev[i]) & 0xFF
        elif ftype == 3:
            for i in range(stride):
                left = row[i - bpp] if i >= bpp else 0
                buf[i] = (row[i] - ((left + prev[i]) >> 1)) & 0xFF
        elif ftype == 4:
            for i in range(stride):
                left = row[i - bpp] if i >= bpp else 0
                up = prev[i]
                up_left = prev[i - bpp] if i >= bpp else 0
                buf[i] = (row[i] - _paeth_predictor(left, up, up_left)) & 0xFF
        encoded_rows.append(bytes([ftype]) + bytes(buf))
        prev = row
    ihdr = struct.pack(">IIBBBBB", width, len(rows), 8, 6, 0, 0, 0)
    return (
        PNG_SIGNATURE
        + _png_chunk(b"IHDR", ihdr)
        + _png_chunk(b"IDAT", zlib.compress(b"".join(encoded_rows)))
        + _png_chunk(b"IEND", b"")
    )


def run_self_tests() -> None:
    """Verify stdlib PNG codec (filters 0..4), chunk guards, validator safety, and ADR-0002 scanner."""
    sample_rows = (
        bytes([255, 0, 0, 255, 10, 200, 30, 128]),
        bytes([12, 34, 56, 255, 250, 240, 230, 64]),
        bytes([99, 88, 77, 255, 11, 22, 33, 255]),
        bytes([200, 150, 100, 255, 50, 60, 70, 192]),
        bytes([1, 2, 3, 255, 254, 253, 252, 0]),
    )
    filtered_png = _encode_filtered_test_png(2, sample_rows, (0, 1, 2, 3, 4))
    w, h, decoded = decode_png_rgba32(filtered_png, label="self_test_filters")
    _require_self_check((w, h) == (2, 5) and decoded == sample_rows, "PNG filter 0..4 round-trip mismatch")

    encoded = encode_png_rgba32(2, 5, sample_rows)
    w2, h2, decoded2 = decode_png_rgba32(encoded, label="self_test_encode")
    _require_self_check((w2, h2) == (2, 5) and decoded2 == sample_rows, "PNG encode round-trip mismatch")

    # Verify corrupt CRC fails closed.
    corrupted = bytearray(encoded)
    corrupted[-1] ^= 0xFF
    crc_rejected = False
    try:
        decode_png_rgba32(bytes(corrupted), label="self_test_crc")
    except BuddyAssetError:
        crc_rejected = True
    _require_self_check(crc_rejected, "corrupt PNG CRC was not rejected")

    # Verify unknown critical chunk fails closed.
    ihdr = struct.pack(">IIBBBBB", 1, 1, 8, 6, 0, 0, 0)
    bad_critical = (
        PNG_SIGNATURE
        + _png_chunk(b"IHDR", ihdr)
        + _png_chunk(b"XXXX", b"")
        + _png_chunk(b"IDAT", zlib.compress(b"\x00\x00\x00\x00\x00"))
        + _png_chunk(b"IEND", b"")
    )
    crit_rejected = False
    try:
        decode_png_rgba32(bad_critical, label="self_test_critical")
    except BuddyAssetError:
        crit_rejected = True
    _require_self_check(crit_rejected, "unknown critical PNG chunk was not rejected")

    # Verify unhashable JSON values return validation errors rather than TypeError.
    malformed_errs = validate_buddy_contract(
        {
            "quips": {"idle": [["x"], "ok", "ok2"], "work": ["aa", "bb", "cc"], "react": ["aa", "bb", "cc"]},
            "oled": {"color_token": ["states.alert"], "accent_hex": "#FF6A5C"},
        },
        "pincer",
    )
    _require_self_check(bool(malformed_errs), "unhashable JSON fields were not flagged")

    # Verify ADR-0002 scanner catches dynamic forbidden prefix.
    sample_leak = FORBIDDEN_PATH_TOKENS[0] + "alice/sheet.png"
    _require_self_check(
        bool(check_adr_0002_text(sample_leak, "self_test")),
        "ADR-0002 scanner missed forbidden path token",
    )


def _atomic_write_bytes(path: Path, data: bytes) -> None:
    if path.is_symlink():
        raise BuddyAssetError(f"Refusing to overwrite symlink target: {path}")
    tmp_path: Path | None = None
    try:
        with tempfile.NamedTemporaryFile(
            mode="wb",
            dir=path.parent,
            prefix=f".{path.name}.",
            suffix=".tmp",
            delete=False,
        ) as fh:
            tmp_path = Path(fh.name)
            fh.write(data)
            fh.flush()
        os.replace(tmp_path, path)
        tmp_path = None
    except OSError as err:
        raise BuddyAssetError(f"Failed to atomically write {path}: {err}") from err
    finally:
        if tmp_path is not None:
            try:
                tmp_path.unlink(missing_ok=True)
            except OSError:
                pass


def generate_buddies(buddies_dir: Path, manifest_path: Path, source_path: Path) -> dict[str, Any]:
    """Slice source sheet and write all 16 spec/buddies/<id>/{sheet.png,buddy.json} folders."""
    if buddies_dir.is_symlink():
        raise BuddyAssetError(f"Buddies directory must not be a symlink: {buddies_dir}")
    characters, poses = _load_manifest(manifest_path)
    source_rows = _load_source_sheet(source_path)

    # Stage and validate all 16 buddies before writing any file to disk.
    staged: list[tuple[str, bytes, bytes]] = []
    for char in characters:
        slug = char["slug"]
        y0 = char["sheetYOffsetPx"]
        strip_rows = source_rows[y0 : y0 + EXPECTED_STRIP_H]
        _check_non_empty_frames(strip_rows, f"source[{slug}]")

        png_bytes = encode_png_rgba32(EXPECTED_STRIP_W, EXPECTED_STRIP_H, strip_rows)
        payload = build_buddy_payload(char, poses, strip_rows)
        contract_errors = validate_buddy_contract(payload, slug)
        if contract_errors:
            raise BuddyAssetError("; ".join(contract_errors))

        json_bytes = (json.dumps(payload, indent=2, ensure_ascii=False) + "\n").encode("utf-8")
        staged.append((slug, png_bytes, json_bytes))

    written: list[str] = []
    for slug, png_bytes, json_bytes in staged:
        buddy_dir = buddies_dir / slug
        if buddy_dir.is_symlink():
            raise BuddyAssetError(f"Buddy directory must not be a symlink: {buddy_dir}")
        try:
            buddy_dir.mkdir(parents=True, exist_ok=True)
        except OSError as err:
            raise BuddyAssetError(f"Failed to create directory {buddy_dir}: {err}") from err
        _atomic_write_bytes(buddy_dir / "sheet.png", png_bytes)
        _atomic_write_bytes(buddy_dir / "buddy.json", json_bytes)
        written.append(slug)

    return {
        "mode": "generate",
        "buddies_generated": len(written),
        "slugs": written,
    }


def verify_buddies(
    buddies_dir: Path,
    manifest_path: Path,
    source_path: Path | None = None,
) -> dict[str, Any]:
    """Verify all 16 per-buddy folders, PNG strips, buddy.json files, and hygiene invariants."""
    run_self_tests()
    if buddies_dir.is_symlink() or not buddies_dir.is_dir():
        raise BuddyAssetError(f"Buddies directory must be a real directory: {buddies_dir}")
    characters, poses = _load_manifest(manifest_path)
    source_rows = _load_source_sheet(source_path) if source_path is not None else None

    errors: list[str] = []
    expected_slugs = {ch["slug"] for ch in characters}

    # Check script itself for ADR-0002 path hygiene.
    script_path = Path(__file__).resolve()
    errors.extend(check_adr_0002_text(_read_regular_text(script_path, script_path.name), script_path.name))

    # Enforce zero stray directories/files (e.g. no extras/ or overlay folders).
    allowed_manifest_name = (
        manifest_path.name
        if manifest_path.parent.resolve() == buddies_dir.resolve()
        else "manifest.json"
    )
    allowed_top_entries = expected_slugs | {allowed_manifest_name}
    try:
        actual_top_entries = {entry.name for entry in buddies_dir.iterdir()}
    except OSError as err:
        raise BuddyAssetError(f"Failed to list {buddies_dir}: {err}") from err
    unexpected_top = sorted(actual_top_entries - allowed_top_entries)
    if unexpected_top:
        errors.append(f"Unexpected entries in {buddies_dir.name}/: {unexpected_top}")

    checked_slugs: list[str] = []
    for char in characters:
        slug = char["slug"]
        buddy_dir = buddies_dir / slug
        if buddy_dir.is_symlink() or not buddy_dir.is_dir():
            errors.append(f"Missing or invalid buddy directory: {slug}/")
            continue

        try:
            entries = list(buddy_dir.iterdir())
        except OSError as err:
            errors.append(f"Failed to list {slug}/: {err}")
            continue
        entry_names = {entry.name for entry in entries}
        if entry_names != {"sheet.png", "buddy.json"}:
            errors.append(
                f"{slug}/ must contain strictly ['buddy.json', 'sheet.png'], got {sorted(entry_names)}"
            )
            continue

        if any(entry.is_symlink() or not entry.is_file() for entry in entries):
            errors.append(f"{slug}/ must contain only regular files (no symlinks or subdirs)")
            continue

        sheet_file = buddy_dir / "sheet.png"
        json_file = buddy_dir / "buddy.json"

        try:
            sheet_bytes = _read_regular_file_bytes(sheet_file, f"{slug}/sheet.png")
            w, h, strip_rows = decode_png_rgba32(sheet_bytes, label=f"{slug}/sheet.png")
            if (w, h) != (EXPECTED_STRIP_W, EXPECTED_STRIP_H):
                errors.append(
                    f"{slug}/sheet.png dimensions must be {EXPECTED_STRIP_W}x{EXPECTED_STRIP_H}, got {w}x{h}"
                )
                continue
            _check_non_empty_frames(strip_rows, f"{slug}/sheet.png")
            if source_rows is not None:
                y0 = char["sheetYOffsetPx"]
                expected_rows = source_rows[y0 : y0 + EXPECTED_STRIP_H]
                if strip_rows != expected_rows:
                    errors.append(f"{slug}/sheet.png pixels differ from source sheet slice")
        except BuddyAssetError as err:
            errors.append(str(err))
            continue

        try:
            raw_text = _read_regular_text(json_file, f"{slug}/buddy.json")
            doc = json.loads(raw_text, parse_constant=_reject_json_constant)
        except (json.JSONDecodeError, BuddyAssetError) as err:
            errors.append(f"{slug}/buddy.json parse failed: {err}")
            continue

        errors.extend(validate_buddy_contract(doc, slug))

        expected_doc = build_buddy_payload(char, poses, strip_rows)
        if doc != expected_doc:
            errors.append(f"{slug}/buddy.json drifted from canonical manifest/Section 02 spec")
        else:
            expected_text = json.dumps(expected_doc, indent=2, ensure_ascii=False) + "\n"
            if raw_text != expected_text:
                errors.append(f"{slug}/buddy.json formatting is not canonical (re-run split-buddies.py)")

        checked_slugs.append(slug)

    if errors:
        raise BuddyAssetError("\n".join(errors))

    return {
        "mode": "check",
        "ok": True,
        "buddies_verified": len(checked_slugs),
        "source_pixel_checked": source_rows is not None,
        "slugs": checked_slugs,
    }


def _parse_args(argv: Sequence[str] | None = None) -> argparse.Namespace:
    repo_root = Path(__file__).resolve().parent.parent
    default_buddies_dir = repo_root / "spec" / "buddies"

    parser = argparse.ArgumentParser(
        description="Slice monolithic OwO buddy sheet into 16 per-buddy folders and verify assets."
    )
    parser.add_argument(
        "--source",
        type=Path,
        default=None,
        help="Path to the 512x4096 RGBA32 owo-buddies-sheet.png (required for generation; optional pixel check in --check mode).",
    )
    parser.add_argument(
        "--buddies-dir",
        type=Path,
        default=default_buddies_dir,
        help="Target buddies directory (default: spec/buddies).",
    )
    parser.add_argument(
        "--manifest",
        type=Path,
        default=None,
        help="Path to manifest.json (default: <buddies-dir>/manifest.json).",
    )
    parser.add_argument(
        "--check",
        action="store_true",
        help="Verify all 16 per-buddy folders, PNG strips, and buddy.json files without writing.",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        help="Emit machine-readable JSON summary on stdout.",
    )
    return parser.parse_args(argv)


def main(argv: Sequence[str] | None = None) -> int:
    args = _parse_args(argv)
    # Keep paths unresolved so symlink checks in loaders fail closed on symlinked inputs.
    buddies_dir = args.buddies_dir
    manifest_path = args.manifest if args.manifest is not None else (buddies_dir / "manifest.json")
    source_path = args.source

    try:
        if args.check:
            summary = verify_buddies(buddies_dir, manifest_path, source_path)
        else:
            if source_path is None:
                raise BuddyAssetError(
                    "--source <path/to/owo-buddies-sheet.png> is required in generate mode"
                )
            run_self_tests()
            summary = generate_buddies(buddies_dir, manifest_path, source_path)
    except BuddyAssetError as err:
        if args.json:
            print(json.dumps({"ok": False, "error": str(err)}, indent=2))
        else:
            print(f"ERROR: {err}", file=sys.stderr)
        return 1

    if args.json:
        print(json.dumps(summary, indent=2))
    else:
        if args.check:
            extra = " (with pixel-exact source check)" if summary["source_pixel_checked"] else ""
            print(f"OK: verified {summary['buddies_verified']}/16 buddies{extra}")
        else:
            print(f"OK: generated {summary['buddies_generated']}/16 buddies in {buddies_dir}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
