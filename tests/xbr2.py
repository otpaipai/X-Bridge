#!/usr/bin/env python3
"""Shared XBR3 wire framing helpers for Python raw-wire E2E tests.

Matches `crates/protocol/src/{lib,codec,control,window}.rs` and
`crates/transport/src/lib.rs`:
- Magic `b"XBR3"`, version `3`, full header 32 bytes (`<4sHHIIQQ`)
- Micro-header magic `b"XM"`, 12 bytes (`<2sBBII`) on the High lane when
  `flags == 0 && tag <= 255 && len(body) <= 255 && epoch <= u32::MAX && frame <= u32::MAX`
- 48 KiB multiplexed chunking (`WIRE_CHUNK_MORE = 1 << 30`,
  `WIRE_LANE_BULK = 1 << 31`, bulk tags: `FRAME` (1), `FRAME_SLICE` (5), and `48..=63 | 66..=74`)
- 38-byte `window::Receipt` body (`<QBBQQQHH`)
- Compact `Rect` (`<hhHH`) and `Blit` origin (`<hh`)
- Required `MIN_COMPAT_FEATURES = 0x0FFFFFFF` plus optional slices and interactive moves
"""
from dataclasses import dataclass
import struct
import weakref

MAGIC = b'XBR3'
VERSION = 3
MICRO_MAGIC = b'XM'

HEADER = struct.Struct('<4sHHIIQQ')
MICRO_HEADER = struct.Struct('<2sBBII')
RECEIPT = struct.Struct('<QBBQQQHH')
RECT = struct.Struct('<hhHH')
BLIT_ORIGIN = struct.Struct('<hh')

MAX_BODY = 192 * 1024 * 1024
MAX_CONTROL = 65536
WIRE_CHUNK_SIZE = 48 * 1024
WIRE_CHUNK_MORE = 1 << 30
WIRE_LANE_BULK = 1 << 31
WIRE_LEN_MASK = ~(WIRE_CHUNK_MORE | WIRE_LANE_BULK) & 0xFFFFFFFF

TAG_FRAME = 1
TAG_APPLIED = 2
TAG_INVALIDATE = 3
TAG_FRAME_SLICE = 5
TAG_OPEN = 64
TAG_RECEIPT = 65

BASE_FEATURES = 0x1FFF
FEAT_LAYER_COPY = 1 << 25
FEAT_LZ4_BLOCKS = 1 << 26
FEAT_LZ4_FINE_BLOCKS = 1 << 27
FEAT_XBR3_SLICES = 1 << 28
FEAT_INTERACTIVE_MOVE = 1 << 29
MIN_COMPAT_FEATURES = 0x1FFFFFF | FEAT_LAYER_COPY | FEAT_LZ4_BLOCKS | FEAT_LZ4_FINE_BLOCKS
RAW_OR_LZ4_FLAGS = (0, 1, 1 | 0x20, 1 | 0x60)
NEGOTIATE = MIN_COMPAT_FEATURES | FEAT_XBR3_SLICES | FEAT_INTERACTIVE_MOVE

ROOT_HANDLE = (0, 1)
OP_ALPHA_GLYPH_DEF = 12
OP_GLYPH_RUN = 13
OP_CREATE_LAYER = 14
OP_UPDATE_LAYER = 15
OP_DROP_LAYER = 16
OP_SET_SCENE = 17
OP_COPY_LAYER = 19
OP_INTERACTIVE_MOVE = 20

_OP_HDR = struct.Struct('<III')
_GLYPH_DEF = struct.Struct('<HBB')
_GLYPH_RUN_TAIL = struct.Struct('<IH')
_GLYPH_ITEM = struct.Struct('<Hhh')
_CREATE_LAYER = struct.Struct('<HHB')
_SCENE_COUNT = struct.Struct('<H')
_SCENE_ENTRY = struct.Struct('<IIhhBH')
_U32 = struct.Struct('<I')


def pack_op_alpha_glyph_def(index: int, width: int, height: int, alpha: bytes) -> bytes:
    if len(alpha) != width * height:
        raise ValueError(('alpha length mismatch', len(alpha), width, height))
    return _OP_HDR.pack(OP_ALPHA_GLYPH_DEF, *ROOT_HANDLE) + _GLYPH_DEF.pack(index, width, height) + alpha


def pack_op_glyph_run(
    dst: tuple[int, int],
    clip: tuple[int, int, int, int],
    fg: int,
    glyphs: list[tuple[int, int, int]],
) -> bytes:
    parts = [_OP_HDR.pack(OP_GLYPH_RUN, *dst), pack_rect(*clip), _GLYPH_RUN_TAIL.pack(fg, len(glyphs))]
    parts.extend(_GLYPH_ITEM.pack(idx, x, y) for idx, x, y in glyphs)
    return b''.join(parts)


def pack_op_create_layer(layer: tuple[int, int], w: int, h: int, opaque: bool) -> bytes:
    return _OP_HDR.pack(OP_CREATE_LAYER, *layer) + _CREATE_LAYER.pack(w, h, int(bool(opaque)))


def pack_op_update_layer(
    layer: tuple[int, int],
    rect: tuple[int, int, int, int],
    data: bytes,
    compressed: bool = False,
) -> bytes:
    enc_len = len(data) if compressed else 0
    return _OP_HDR.pack(OP_UPDATE_LAYER, *layer) + pack_rect(*rect) + _U32.pack(enc_len) + data


def pack_op_copy_layer(layer, origin, rect) -> bytes:
    return _OP_HDR.pack(OP_COPY_LAYER, *layer) + pack_blit_origin(*origin) + pack_rect(*rect)


def pack_op_drop_layer(layer: tuple[int, int]) -> bytes:
    return _OP_HDR.pack(OP_DROP_LAYER, *layer)


def pack_op_set_scene(
    placements: list[tuple[tuple[int, int], int, int, int, list[tuple[int, int, int, int]]]],
) -> bytes:
    parts = [_OP_HDR.pack(OP_SET_SCENE, *ROOT_HANDLE), _SCENE_COUNT.pack(len(placements))]
    for layer, x, y, opacity, clips in placements:
        parts.append(_SCENE_ENTRY.pack(layer[0], layer[1], x, y, opacity, len(clips)))
        parts.extend(pack_rect(*c) for c in clips)
    return b''.join(parts)


def decode_phase2_op(buf: bytes | bytearray | memoryview, offset: int = 0) -> tuple[dict, int]:
    """Decode one Phase 2 op (12..=17) starting at `offset`, returning `(op_dict, next_offset)`."""
    tag, dst_id, dst_gen = _OP_HDR.unpack_from(buf, offset)
    pos = offset + _OP_HDR.size
    dst = (dst_id, dst_gen)
    mv = memoryview(buf)
    if tag == OP_ALPHA_GLYPH_DEF:
        if dst != ROOT_HANDLE:
            raise ValueError(('bad alpha glyph target', dst))
        index, width, height = _GLYPH_DEF.unpack_from(mv, pos)
        pos += _GLYPH_DEF.size
        n = width * height
        alpha = bytes(mv[pos:pos + n])
        if len(alpha) != n:
            raise ValueError('truncated alpha glyph')
        return {'op': 'alpha_glyph_def', 'index': index, 'width': width, 'height': height, 'alpha': alpha}, pos + n
    if tag == OP_GLYPH_RUN:
        clip = unpack_rect(mv, pos)
        pos += RECT.size
        fg, count = _GLYPH_RUN_TAIL.unpack_from(mv, pos)
        pos += _GLYPH_RUN_TAIL.size
        glyphs = []
        for _ in range(count):
            glyphs.append(_GLYPH_ITEM.unpack_from(mv, pos))
            pos += _GLYPH_ITEM.size
        return {'op': 'glyph_run', 'dst': dst, 'clip': clip, 'fg': fg, 'glyphs': glyphs}, pos
    if tag == OP_CREATE_LAYER:
        w, h, opaque = _CREATE_LAYER.unpack_from(mv, pos)
        pos += _CREATE_LAYER.size
        if opaque not in (0, 1):
            raise ValueError(('invalid layer opaque flag', opaque))
        return {'op': 'create_layer', 'layer': dst, 'w': w, 'h': h, 'opaque': bool(opaque)}, pos
    if tag == OP_UPDATE_LAYER:
        rect = unpack_rect(mv, pos)
        pos += RECT.size
        (enc_len,) = _U32.unpack_from(mv, pos)
        pos += _U32.size
        raw_len = rect[2] * rect[3] * 4
        n = enc_len if enc_len else raw_len
        data = bytes(mv[pos:pos + n])
        if len(data) != n:
            raise ValueError('truncated update_layer payload')
        return {'op': 'update_layer', 'layer': dst, 'rect': rect, 'compressed': enc_len != 0, 'data': data}, pos + n
    if tag == OP_COPY_LAYER:
        origin = unpack_blit_origin(mv, pos)
        pos += BLIT_ORIGIN.size
        rect = unpack_rect(mv, pos)
        return {'op': 'copy_layer', 'layer': dst, 'origin': origin, 'rect': rect}, pos + RECT.size
    if tag == OP_INTERACTIVE_MOVE:
        return {'op': 'interactive_move', 'layer': dst}, pos
    if tag == OP_DROP_LAYER:
        return {'op': 'drop_layer', 'layer': dst}, pos
    if tag == OP_SET_SCENE:
        if dst != ROOT_HANDLE:
            raise ValueError(('bad set_scene target', dst))
        (count,) = _SCENE_COUNT.unpack_from(mv, pos)
        pos += _SCENE_COUNT.size
        placements = []
        for _ in range(count):
            lid, lgen, x, y, opacity, clip_count = _SCENE_ENTRY.unpack_from(mv, pos)
            pos += _SCENE_ENTRY.size
            clips = []
            for _ in range(clip_count):
                clips.append(unpack_rect(mv, pos))
                pos += RECT.size
            placements.append({'layer': (lid, lgen), 'x': x, 'y': y, 'opacity': opacity, 'clip': clips})
        return {'op': 'set_scene', 'placements': placements}, pos
    raise ValueError(('unsupported phase2 opcode', tag))


def is_bulk_tag(tag: int) -> bool:
    return tag in (TAG_FRAME, TAG_FRAME_SLICE) or (48 <= tag <= 63) or (66 <= tag <= 74)


def can_use_micro_header(tag: int, body_len: int, flags: int, epoch: int, frame: int) -> bool:
    return (
        not is_bulk_tag(tag)
        and flags == 0
        and 0 <= tag <= 0xFF
        and 0 <= body_len <= 0xFF
        and 0 <= epoch <= 0xFFFFFFFF
        and 0 <= frame <= 0xFFFFFFFF
    )


def pack_receipt(
    serial: int,
    applied: bool = True,
    renew: bool = False,
    server_send_us: int = 0,
    client_recv_us: int = 0,
    client_apply_us: int = 0,
    vsync_period_us: int = 0,
    vsync_phase_us: int = 0,
    validate: bool = True,
) -> bytes:
    if validate and (serial <= 0 or (not applied and renew)):
        raise ValueError(('invalid receipt', serial, applied, renew))
    return RECEIPT.pack(
        serial,
        int(bool(applied)),
        int(bool(renew)),
        server_send_us,
        client_recv_us,
        client_apply_us,
        vsync_period_us,
        vsync_phase_us,
    )


def unpack_receipt(body: bytes) -> tuple[int, bool, bool, int, int, int]:
    if len(body) != RECEIPT.size:
        raise ValueError(('invalid receipt length', len(body)))
    serial, applied, renew, server_send_us, client_recv_us, client_apply_us, _, _ = RECEIPT.unpack(body)
    if serial == 0 or applied not in (0, 1) or renew not in (0, 1) or (applied == 0 and renew == 1):
        raise ValueError(('invalid receipt fields', serial, applied, renew))
    return serial, bool(applied), bool(renew), server_send_us, client_recv_us, client_apply_us


def pack_rect(x: int, y: int, w: int, h: int) -> bytes:
    return RECT.pack(x, y, w, h)


def unpack_rect(buf: bytes | bytearray | memoryview, offset: int = 0) -> tuple[int, int, int, int]:
    return RECT.unpack_from(buf, offset)


def pack_blit_origin(sx: int, sy: int) -> bytes:
    return BLIT_ORIGIN.pack(sx, sy)


def unpack_blit_origin(buf: bytes | bytearray | memoryview, offset: int = 0) -> tuple[int, int]:
    return BLIT_ORIGIN.unpack_from(buf, offset)


def iter_packet_chunks(
    tag: int,
    body: bytes = b'',
    epoch: int = 0,
    frame: int = 0,
    flags: int = 0,
):
    if len(body) > MAX_BODY:
        raise ValueError(('oversized packet body', len(body)))
    if can_use_micro_header(tag, len(body), flags, epoch, frame):
        yield MICRO_HEADER.pack(MICRO_MAGIC, tag, len(body), epoch, frame) + body
        return
    bulk = is_bulk_tag(tag)
    if not body:
        len_field = WIRE_LANE_BULK if bulk else 0
        yield HEADER.pack(MAGIC, VERSION, tag, len_field, flags, epoch, frame)
        return
    view = memoryview(body)
    offset = 0
    total = len(body)
    while offset < total:
        end = min(offset + WIRE_CHUNK_SIZE, total)
        len_field = end - offset
        if end < total:
            len_field |= WIRE_CHUNK_MORE
        if bulk:
            len_field |= WIRE_LANE_BULK
        yield HEADER.pack(MAGIC, VERSION, tag, len_field, flags, epoch, frame)
        yield view[offset:end]
        offset = end


def encode_packet(
    tag: int,
    body: bytes = b'',
    epoch: int = 0,
    frame: int = 0,
    flags: int = 0,
) -> bytes:
    return b''.join(iter_packet_chunks(tag, body, epoch, frame, flags))


def send_packet(
    conn,
    tag: int,
    body: bytes = b'',
    epoch: int = 0,
    frame: int = 0,
    flags: int = 0,
) -> int:
    sent = 0
    for chunk in iter_packet_chunks(tag, body, epoch, frame, flags):
        conn.sendall(chunk)
        sent += len(chunk)
    return sent


@dataclass
class _Assembly:
    tag: int
    flags: int
    epoch: int
    frame: int
    body: bytearray
    wire_bytes: int


class LaneState:
    """Per-connection reassembly slots for High and Bulk XBR3 lanes."""

    def __init__(self) -> None:
        self.high: _Assembly | None = None
        self.bulk: _Assembly | None = None


_STATES: weakref.WeakKeyDictionary = weakref.WeakKeyDictionary()


def _state_for(conn, state: LaneState | None) -> LaneState:
    if state is not None:
        return state
    found = _STATES.get(conn)
    if found is None:
        found = LaneState()
        _STATES[conn] = found
    return found


def recv_exact(conn, count: int) -> bytes:
    buf = bytearray()
    while len(buf) < count:
        chunk = conn.recv(count - len(buf))
        if not chunk:
            raise EOFError(f'EOF after {len(buf)}/{count} bytes')
        buf.extend(chunk)
    return bytes(buf)


def read_chunk_header(
    conn,
    max_body: int = MAX_BODY,
) -> tuple[str, int, int, int, int, int, bool, int]:
    """Read one XBR3 micro or full header without reading its payload bytes.

    Returns `(lane, tag, chunk_len, flags, epoch, frame, has_more, hdr_len)`.
    """
    prefix = recv_exact(conn, 2)
    cap = min(max_body, MAX_BODY)
    if prefix == MICRO_MAGIC:
        rest = recv_exact(conn, MICRO_HEADER.size - 2)
        magic, tag, chunk_len, epoch, frame = MICRO_HEADER.unpack(prefix + rest)
        if magic != MICRO_MAGIC:
            raise RuntimeError(('bad micro header magic', magic))
        if chunk_len > cap:
            raise RuntimeError(('oversized micro packet', chunk_len, cap))
        return 'high', tag, chunk_len, 0, epoch, frame, False, MICRO_HEADER.size
    if prefix == MAGIC[:2]:
        rest = recv_exact(conn, HEADER.size - 2)
        magic, ver, tag, raw_len, flags, epoch, frame = HEADER.unpack(prefix + rest)
        if magic != MAGIC or ver != VERSION:
            raise RuntimeError(('bad packet header', magic, ver, tag))
        has_more = bool(raw_len & WIRE_CHUNK_MORE)
        is_bulk = bool(raw_len & WIRE_LANE_BULK)
        chunk_len = raw_len & WIRE_LEN_MASK
        if has_more and (chunk_len == 0 or chunk_len > WIRE_CHUNK_SIZE):
            raise RuntimeError(('invalid chunk header length', chunk_len, has_more))
        if chunk_len > cap:
            raise RuntimeError(('oversized chunk', chunk_len, cap))
        lane = 'bulk' if is_bulk else 'high'
        return lane, tag, chunk_len, flags, epoch, frame, has_more, HEADER.size
    raise RuntimeError(('unsupported packet magic prefix', prefix))


def _discard_exact(conn, count: int) -> None:
    remaining = count
    while remaining > 0:
        chunk = conn.recv(min(remaining, 65536))
        if not chunk:
            raise EOFError(f'EOF with {remaining} bytes remaining')
        remaining -= len(chunk)


def drain_chunked(
    conn,
    lane: str,
    tag: int,
    chunk_len: int,
    flags: int,
    epoch: int,
    frame: int,
    has_more: bool,
    hdr_len: int,
    max_body: int = MAX_BODY,
    on_interleaved=None,
) -> tuple[int, int]:
    """Drain a packet after its first header has already been read.

    Returns `(total_body_bytes, total_wire_bytes)`. Interleaved packets on the
    other lane (e.g. a High-lane packet preempting a Bulk frame) are reassembled
    and passed to `on_interleaved` if provided.
    """
    cap = min(max_body, MAX_BODY)
    _discard_exact(conn, chunk_len)
    total_body = chunk_len
    total_wire = hdr_len + chunk_len
    other_asm: _Assembly | None = None
    while has_more:
        n_lane, n_tag, n_len, n_flags, n_epoch, n_frame, n_more, n_hdr = read_chunk_header(conn, cap)
        if n_lane != lane:
            if n_hdr == MICRO_HEADER.size and other_asm is not None:
                raise RuntimeError('micro header interleaved with active assembly')
            data = recv_exact(conn, n_len) if n_len else b''
            if other_asm is None:
                if not n_more:
                    if on_interleaved is not None:
                        on_interleaved(n_tag, n_flags, n_epoch, n_frame, data, n_hdr + n_len)
                else:
                    other_asm = _Assembly(n_tag, n_flags, n_epoch, n_frame, bytearray(data), n_hdr + n_len)
            else:
                if (other_asm.tag, other_asm.flags, other_asm.epoch, other_asm.frame) != (
                    n_tag, n_flags, n_epoch, n_frame
                ):
                    raise RuntimeError('mismatched interleaved continuation chunk')
                if n_len == 0 or n_len > WIRE_CHUNK_SIZE or len(other_asm.body) + n_len > cap:
                    raise RuntimeError(('invalid interleaved chunk', n_len))
                other_asm.body.extend(data)
                other_asm.wire_bytes += n_hdr + n_len
                if not n_more:
                    if on_interleaved is not None:
                        on_interleaved(
                            other_asm.tag,
                            other_asm.flags,
                            other_asm.epoch,
                            other_asm.frame,
                            bytes(other_asm.body),
                            other_asm.wire_bytes,
                        )
                    other_asm = None
            continue
        if (tag, flags, epoch, frame) != (n_tag, n_flags, n_epoch, n_frame):
            raise RuntimeError('mismatched continuation chunk')
        if n_len == 0 or n_len > WIRE_CHUNK_SIZE or total_body + n_len > cap:
            raise RuntimeError(('invalid continuation chunk', n_len, total_body, cap))
        _discard_exact(conn, n_len)
        total_body += n_len
        total_wire += n_hdr + n_len
        has_more = n_more
    if other_asm is not None:
        raise RuntimeError('incomplete interleaved packet at end of drain')
    return total_body, total_wire


def recv_packet(
    conn,
    max_body: int = MAX_BODY,
    state: LaneState | None = None,
) -> tuple[int, int, int, int, bytes, int]:
    """Read and reassemble one complete XBR3 packet.

    Returns `(tag, flags, epoch, frame, body, wire_bytes)`.
    """
    lanes = _state_for(conn, state)
    cap = min(max_body, MAX_BODY)
    while True:
        lane, tag, chunk_len, flags, epoch, frame, has_more, hdr_len = read_chunk_header(conn, cap)
        slot = lanes.bulk if lane == 'bulk' else lanes.high
        if hdr_len == MICRO_HEADER.size and slot is not None:
            raise RuntimeError('micro header interleaved with active high assembly')
        if slot is None:
            data = recv_exact(conn, chunk_len) if chunk_len else b''
            wire_bytes = hdr_len + chunk_len
            if not has_more:
                return tag, flags, epoch, frame, data, wire_bytes
            asm = _Assembly(tag, flags, epoch, frame, bytearray(data), wire_bytes)
            if lane == 'bulk':
                lanes.bulk = asm
            else:
                lanes.high = asm
            continue
        if (slot.tag, slot.flags, slot.epoch, slot.frame) != (tag, flags, epoch, frame):
            raise RuntimeError(('mismatched continuation chunk', (slot.tag, slot.epoch, slot.frame), (tag, epoch, frame)))
        if chunk_len == 0 or chunk_len > WIRE_CHUNK_SIZE:
            raise RuntimeError(('invalid continuation chunk length', chunk_len))
        if len(slot.body) + chunk_len > cap:
            raise RuntimeError(('oversized reassembled packet', len(slot.body) + chunk_len, cap))
        data = recv_exact(conn, chunk_len)
        slot.body.extend(data)
        slot.wire_bytes += hdr_len + chunk_len
        if not has_more:
            if lane == 'bulk':
                lanes.bulk = None
            else:
                lanes.high = None
            return slot.tag, slot.flags, slot.epoch, slot.frame, bytes(slot.body), slot.wire_bytes
