#!/usr/bin/env python3
"""Versioned formal-body receipts with lossless byte-oriented output capture."""
from hashlib import sha256
import re

from closeout_config import body_definition

IDENTITY_KEY = "formal_body"
DIGEST_KEY = "formal_body_sha256"
FORMAT_KEY = "formal_body_format"
ENCODING_KEY = "formal_body_output_encoding"
LENGTH_KEY = "formal_body_output_bytes"
HEX_BEGIN = "formal_body_output_hex_begin"
HEX_END = "formal_body_output_hex_end"
OUTPUT_KEY = "formal_body_output_sha256"
UTF8_KEY = "formal_body_output_utf8"
STATUS_KEY = "formal_body_exit_status"
LEGACY_FORMAT = "closeout-formal-body-v1"
CURRENT_FORMAT = "closeout-formal-body-v2"
CURRENT_KEYS = (IDENTITY_KEY, DIGEST_KEY, FORMAT_KEY, ENCODING_KEY, LENGTH_KEY,
                HEX_BEGIN, HEX_END, OUTPUT_KEY, UTF8_KEY, STATUS_KEY)

def output_utf8(output):
    try:
        return True, output.decode("utf-8")
    except UnicodeDecodeError:
        return False, None

def execution_bytes(stage, output, status):
    """Serialize every original byte without allowing output to alter framing."""
    if not 0 <= status <= 255:
        raise ValueError("invalid body exit status")
    identity, digest = body_definition(stage)
    valid_utf8, _text = output_utf8(output)
    encoded = output.hex()
    hex_lines = [encoded[index:index + 96] for index in range(0, len(encoded), 96)]
    lines = [f"{IDENTITY_KEY}={identity}", f"{DIGEST_KEY}={digest}",
             f"{FORMAT_KEY}={CURRENT_FORMAT}", f"{ENCODING_KEY}=hex",
             f"{LENGTH_KEY}={len(output)}", HEX_BEGIN, *hex_lines, HEX_END,
             f"{OUTPUT_KEY}={sha256(output).hexdigest()}",
             f"{UTF8_KEY}={'valid' if valid_utf8 else 'invalid'}",
             f"{STATUS_KEY}={status}"]
    return ("\n".join(lines) + "\n").encode("ascii")

def empty_execution():
    return {"present": False, "valid": False, "errors": [], "identity": None,
            "digest": None, "status": None, "format": None, "encoding": None,
            "output_bytes": None, "output_text": None, "output_digest": None,
            "utf8_valid": None, "finish_errors": ()}

def field_value(line, key):
    match = re.fullmatch(re.escape(key) + r"=(.*)\n", line)
    return match.group(1) if match else None

def decode_legacy(lines, result, errors):
    result["format"] = LEGACY_FORMAT
    candidates = []
    for index in range(2, len(lines) - 1):
        output_match = re.fullmatch(OUTPUT_KEY + r"=([0-9a-f]{64})\n", lines[index])
        status_match = re.fullmatch(STATUS_KEY + r"=([0-9]+)\n", lines[index + 1])
        if output_match or status_match:
            if not output_match or not status_match:
                errors.append("malformed_body_receipt")
            else:
                candidates.append((index, output_match.group(1), status_match.group(1)))
    if len(candidates) != 1:
        errors.append("body_receipt_count=" + str(len(candidates)))
        return
    index, output_digest, status_text = candidates[0]
    status = int(status_text)
    if not 0 <= status <= 255:
        errors.append("invalid_body_exit_status")
    trailing = lines[index + 2:]
    if any(not line.startswith("finish_error=") for line in trailing):
        errors.append("data_after_body_receipt")
    output = "".join(lines[2:index]).encode("utf-8")
    if sha256(output).hexdigest() != output_digest:
        errors.append("body_output_hash_mismatch")
    result.update(status=status, output_digest=output_digest, output_bytes=output,
                  output_text=output.decode("utf-8"), encoding="utf-8", utf8_valid=True,
                  finish_errors=tuple(line.rstrip("\n") for line in trailing
                                      if line.startswith("finish_error=")))

def decode_current(lines, result, errors):
    result["format"] = field_value(lines[2], FORMAT_KEY)
    if result["format"] != CURRENT_FORMAT:
        errors.append("unsupported_body_format")
        return
    if len(lines) < 10:
        errors.append("malformed_body_receipt")
        return
    for key in CURRENT_KEYS:
        needle = key + "\n" if key in (HEX_BEGIN, HEX_END) else key + "="
        count = sum(line == needle if key in (HEX_BEGIN, HEX_END)
                    else line.startswith(needle) for line in lines)
        if count != 1:
            errors.append(f"body_field_count={key}:{count}")
    if field_value(lines[3], ENCODING_KEY) != "hex" or lines[5] != HEX_BEGIN + "\n":
        errors.append("malformed_body_encoding")
        return
    result["encoding"] = "hex"
    try:
        end = lines.index(HEX_END + "\n", 6)
    except ValueError:
        errors.append("missing_body_hex_end")
        return
    hex_lines = lines[6:end]
    if any(not re.fullmatch(r"(?:[0-9a-f]{2}){1,48}\n", line) for line in hex_lines):
        errors.append("malformed_body_hex")
        return
    if any(len(line) != 97 for line in hex_lines[:-1]):
        errors.append("noncanonical_body_hex_wrapping")
    output = bytes.fromhex("".join(line.rstrip("\n") for line in hex_lines))
    length_text = field_value(lines[4], LENGTH_KEY)
    if not length_text or not re.fullmatch(r"0|[1-9][0-9]*", length_text):
        errors.append("malformed_body_output_length")
    elif int(length_text) != len(output):
        errors.append("body_output_length_mismatch")
    receipt = lines[end + 1:end + 4]
    if len(receipt) != 3:
        errors.append("malformed_body_receipt")
        return
    output_digest = field_value(receipt[0], OUTPUT_KEY)
    utf8_receipt = field_value(receipt[1], UTF8_KEY)
    status_text = field_value(receipt[2], STATUS_KEY)
    if not output_digest or not re.fullmatch(r"[0-9a-f]{64}", output_digest):
        errors.append("malformed_body_output_digest")
    elif sha256(output).hexdigest() != output_digest:
        errors.append("body_output_hash_mismatch")
    valid_utf8, text = output_utf8(output)
    if utf8_receipt not in ("valid", "invalid"):
        errors.append("malformed_body_utf8_receipt")
    elif valid_utf8 != (utf8_receipt == "valid"):
        errors.append("body_utf8_receipt_mismatch")
    if not status_text or not re.fullmatch(r"[0-9]+", status_text):
        errors.append("malformed_body_exit_status")
        status = None
    else:
        status = int(status_text)
        if not 0 <= status <= 255:
            errors.append("invalid_body_exit_status")
    trailing = lines[end + 4:]
    if any(not line.startswith("finish_error=") for line in trailing):
        errors.append("data_after_body_receipt")
    result.update(status=status, output_digest=output_digest, output_bytes=output,
                  output_text=text, utf8_valid=valid_utf8,
                  finish_errors=tuple(line.rstrip("\n") for line in trailing
                                      if line.startswith("finish_error=")))

def decode_execution(lines):
    """Decode both formats; only v2 is eligible to become current evidence."""
    if not lines or not lines[0].startswith(IDENTITY_KEY + "="):
        return empty_execution()
    result = dict(empty_execution(), present=True)
    errors = []
    if len(lines) < 4 or not lines[1].startswith(DIGEST_KEY + "="):
        result["errors"] = ["malformed_body_prelude"]
        return result
    result["identity"] = field_value(lines[0], IDENTITY_KEY)
    result["digest"] = field_value(lines[1], DIGEST_KEY)
    if result["identity"] is None:
        errors.append("malformed_body_identity")
    if not result["digest"] or not re.fullmatch(r"[0-9a-f]{64}", result["digest"]):
        errors.append("malformed_body_digest")
    if lines[2].startswith(FORMAT_KEY + "="):
        decode_current(lines, result, errors)
    else:
        decode_legacy(lines, result, errors)
    result["errors"] = sorted(set(errors))
    result["valid"] = not errors
    return result
