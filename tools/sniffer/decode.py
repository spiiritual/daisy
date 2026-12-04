"""Turn a sniff.py capture (JSONL) into readable, schema-less protobuf dumps.

  python -I tools/sniffer/decode.py captures/x.jsonl > captures/x.txt
"""

import json
import sys

SCHEMES = ("be32", "le32", "varint")


def _varint(buf, i):
    """Returns (value, next_index) or None if truncated/overlong."""
    shift = value = 0
    while i < len(buf) and shift < 64:
        b = buf[i]
        i += 1
        value |= (b & 0x7F) << shift
        if not b & 0x80:
            return value, i
        shift += 7
    return None


def _printable(b):
    try:
        s = b.decode("utf-8")
    except UnicodeDecodeError:
        return False
    return len(s) > 0 and all(c.isprintable() or c in "\r\n\t" for c in s)


def decode_pb(buf):
    """Schema-less protobuf decode: [(field_no, wire_type, value)], or None if buf is not valid protobuf."""
    fields, i = [], 0
    while i < len(buf):
        r = _varint(buf, i)
        if r is None:
            return None
        key, i = r
        num, wire = key >> 3, key & 7
        if num == 0:
            return None
        if wire == 0:
            r = _varint(buf, i)
            if r is None:
                return None
            value, i = r
        elif wire == 1 or wire == 5:
            size = 8 if wire == 1 else 4
            if i + size > len(buf):
                return None
            value, i = int.from_bytes(buf[i : i + size], "little"), i + size
        elif wire == 2:
            r = _varint(buf, i)
            if r is None:
                return None
            n, i = r
            if i + n > len(buf):
                return None
            raw, i = buf[i : i + n], i + n
            nested = None if _printable(raw) else decode_pb(raw)
            value = nested if nested else raw
        else:
            return None
        fields.append((num, wire, value))
    return fields


def streams(events):
    """Concatenate io data per (pid, pipe, handle, dir), in first-seen order."""
    out = {}
    for e in events:
        if e.get("ev") != "io":
            continue
        key = (e["pid"], e["pipe"], e["handle"], e["dir"])
        out[key] = out.get(key, b"") + bytes.fromhex(e["data"])
    return out


def split_frames(data, scheme):
    """Split by length prefix; None unless the frames tile data exactly."""
    frames, i = [], 0
    while i < len(data):
        if scheme in ("be32", "le32"):
            if i + 4 > len(data):
                return None
            n = int.from_bytes(data[i : i + 4], "big" if scheme == "be32" else "little")
            i += 4
        elif scheme == "varint":
            r = _varint(data, i)
            if r is None:
                return None
            n, i = r
        else:
            raise ValueError(scheme)
        if i + n > len(data):
            return None
        frames.append(data[i : i + n])
        i += n
    return frames


def guess_scheme(data):
    for scheme in SCHEMES:
        frames = split_frames(data, scheme)
        if frames:
            return scheme
    return "raw"


def render(fields, indent="  "):
    lines = []
    for num, wire, value in fields:
        if isinstance(value, list):
            lines.append(f"{indent}{num} {{")
            lines.extend(render(value, indent + "  "))
            lines.append(f"{indent}}}")
        elif isinstance(value, bytes):
            shown = repr(value.decode("utf-8")) if _printable(value) else value[:64].hex() + ("..." if len(value) > 64 else "")
            lines.append(f"{indent}{num}: {shown}  ({len(value)} bytes)")
        else:
            lines.append(f"{indent}{num}: {value}")
    return lines


def main(path):
    with open(path, encoding="utf-8") as f:
        events = [json.loads(line) for line in f if line.strip()]
    first_t = {}
    for e in events:
        if e.get("ev") == "io":
            first_t.setdefault((e["pid"], e["pipe"], e["handle"], e["dir"]), e["t"])
        elif e.get("ev") in ("open", "attached", "detached", "agent-error"):
            print(f"# {e['ev']}: " + json.dumps({k: v for k, v in e.items() if k != 'ev'}))
    for key, data in streams(events).items():
        pid, pipe, handle, direction = key
        t = first_t[key]
        scheme = guess_scheme(data)
        print(f"\n=== {pipe} handle={handle} pid={pid} dir={direction} first_t={t:.3f} bytes={len(data)} framing={scheme}")
        frames = split_frames(data, scheme) if scheme != "raw" else [data]
        for n, frame in enumerate(frames):
            fields = decode_pb(frame)
            print(f"--- frame {n} ({len(frame)} bytes)")
            if fields is None:
                print("  (not protobuf) " + frame[:128].hex())
            else:
                print("\n".join(render(fields)))


if __name__ == "__main__":
    main(sys.argv[1])
