#!/usr/bin/env python3
"""Fair code-size measurement for (stripped) ELF benchmark binaries.

Our own binaries are linked with ``ld -s``, which discards section headers, so
tools that rely on sections cannot measure them.  Program headers survive, and
for dynamically linked reference binaries the executable ``PT_LOAD`` segment
excludes libc.  Summing the file-backed executable segment therefore gives an
apples-to-apples "code size" metric across static and dynamic builds.

Only the standard library is used: the ELF header and program headers are
parsed directly with :mod:`struct`.
"""

from __future__ import annotations

import os
import struct
import sys
from pathlib import Path

# Program header types / flags from the ELF specification.
PT_LOAD = 1
PT_INTERP = 3
PF_X = 0x1

_ELF_MAGIC = b"\x7fELF"
_ELFCLASS32 = 1
_ELFCLASS64 = 2
_ELFDATA2LSB = 1


def file_bytes(path: str | Path) -> int:
    """Return the total size of *path* in bytes (following symlinks)."""
    return os.path.getsize(os.fspath(path))


def _program_headers(path: str | Path) -> list[tuple[int, int, int]] | None:
    """Parse program headers as ``(p_type, p_flags, p_filesz)`` triples.

    Returns ``None`` for non-ELF files, unsupported classes/endianness, or any
    truncation.  Only little-endian ELF32/ELF64 is supported.
    """
    try:
        with open(path, "rb") as fh:
            data = fh.read()
    except OSError:
        return None

    if len(data) < 16 or data[:4] != _ELF_MAGIC:
        return None

    ei_class = data[4]
    ei_data = data[5]
    if ei_data != _ELFDATA2LSB:
        # Big-endian (or reserved) is unsupported.
        return None

    if ei_class == _ELFCLASS64:
        if len(data) < 0x40:
            return None
        try:
            e_phoff = struct.unpack_from("<Q", data, 0x20)[0]
            e_phentsize = struct.unpack_from("<H", data, 0x36)[0]
            e_phnum = struct.unpack_from("<H", data, 0x38)[0]
        except struct.error:
            return None
        # ELF64: p_type, p_flags, p_offset, p_vaddr, p_paddr, p_filesz,
        # p_memsz, p_align.
        fmt = "<IIQQQQQQ"
        is64 = True
    elif ei_class == _ELFCLASS32:
        if len(data) < 0x34:
            return None
        try:
            e_phoff = struct.unpack_from("<I", data, 0x20)[0]
            e_phentsize = struct.unpack_from("<H", data, 0x2A)[0]
            e_phnum = struct.unpack_from("<H", data, 0x2C)[0]
        except struct.error:
            return None
        # ELF32 uses 32-bit words in the ABI order p_type, p_offset, p_vaddr,
        # p_paddr, p_filesz, p_memsz, p_flags, p_align.
        fmt = "<8I"
        is64 = False
    else:
        return None

    entry_size = struct.calcsize(fmt)
    if e_phentsize < entry_size:
        return None

    table_end = e_phoff + e_phnum * e_phentsize
    if e_phnum and table_end > len(data):
        return None

    headers: list[tuple[int, int, int]] = []
    try:
        for index in range(e_phnum):
            offset = e_phoff + index * e_phentsize
            fields = struct.unpack_from(fmt, data, offset)
            if is64:
                p_type, p_flags, _offset, _vaddr, _paddr, p_filesz, _memsz, _align = fields
            else:
                p_type, _offset, _vaddr, _paddr, p_filesz, _memsz, p_flags, _align = fields
            headers.append((p_type, p_flags, p_filesz))
    except struct.error:
        return None

    return headers


def code_bytes(path: str | Path) -> int | None:
    """Return file-backed bytes of executable ``PT_LOAD`` segments.

    This is the code + rodata payload that actually lives in the executable,
    excluding libc for dynamically linked binaries.  ``None`` if *path* is not
    a parseable little-endian ELF.
    """
    headers = _program_headers(path)
    if headers is None:
        return None
    return sum(
        p_filesz
        for p_type, p_flags, p_filesz in headers
        if p_type == PT_LOAD and (p_flags & PF_X)
    )


def is_dynamic(path: str | Path) -> bool:
    """Return ``True`` if *path* has a ``PT_INTERP`` program header."""
    headers = _program_headers(path)
    if headers is None:
        return False
    return any(p_type == PT_INTERP for p_type, _p_flags, _p_filesz in headers)


def size_report(path: str | Path) -> dict:
    """Return ``{"file": int, "code": int | None, "dynamic": bool}``."""
    return {
        "file": file_bytes(path),
        "code": code_bytes(path),
        "dynamic": is_dynamic(path),
    }


def _check(path: str | Path, *, expect_dynamic: bool | None = None) -> None:
    """Assert the size invariants for one binary."""
    total = file_bytes(path)
    code = code_bytes(path)
    dynamic = is_dynamic(path)

    assert total > 0, f"{path}: file size must be positive"
    assert code is not None, f"{path}: expected a parseable ELF"
    assert code > 0, f"{path}: code size must be positive"
    assert 0 < code <= total, f"{path}: expected 0 < code <= file, got {code} > {total}"
    assert isinstance(dynamic, bool), f"{path}: dynamic must be a bool"
    if expect_dynamic is not None:
        assert dynamic is expect_dynamic, (
            f"{path}: expected dynamic={expect_dynamic}, got {dynamic}"
        )


if __name__ == "__main__":
    # python3 is dynamically linked, so this also exercises PT_INTERP detection.
    _check(sys.executable, expect_dynamic=True)

    if os.path.exists("/bin/true"):
        _check("/bin/true")

    # Resolve relative to this file so the test works from any cwd.
    bf = Path(__file__).resolve().parents[2] / "target" / "release" / "BrainFuck"
    if bf.exists():
        # The Rust compiler artifact is dynamically linked against libc on a
        # normal host build; generated benchmark programs are static.  Verify
        # the metric for whichever form this checkout produced rather than
        # hard-coding a toolchain-dependent dynamic/static assumption.
        _check(bf)

    print("elfsize: ok")
