"""Read the platform and architecture of native executables and runtime libraries."""

from pathlib import Path


def executable_target(source: Path) -> tuple[str, str]:
    with source.open("rb") as stream:
        header = stream.read(64)
        if header[:4] == b"\x7fELF":
            if (len(header) < 64 or header[4] != 2 or header[5] not in (1, 2) or
                    header[6] != 1):
                raise ValueError(f"invalid native ELF header: {source}")
            byte_order = "little" if header[5] == 1 else "big"
            if int.from_bytes(header[16:18], byte_order) not in (2, 3):
                raise ValueError(f"native ELF is not executable or shared: {source}")
            machine = int.from_bytes(header[18:20], byte_order)
            platform = "linux"
            architectures = {62: "x86_64", 183: "aarch64"}
        elif header[:2] == b"MZ":
            if len(header) < 64:
                raise ValueError(f"invalid native Windows header: {source}")
            offset = int.from_bytes(header[0x3c:0x40], "little")
            if not 64 <= offset <= 1024 * 1024:
                raise ValueError(f"invalid native PE header offset: {source}")
            stream.seek(offset)
            coff = stream.read(26)
            if (len(coff) != 26 or coff[:4] != b"PE\x00\x00" or
                    int.from_bytes(coff[20:22], "little") < 2 or
                    int.from_bytes(coff[22:24], "little") & 2 == 0 or
                    int.from_bytes(coff[24:26], "little") != 0x20b):
                raise ValueError(f"invalid native 64-bit PE image: {source}")
            machine = int.from_bytes(coff[4:6], "little")
            platform = "windows"
            architectures = {0x8664: "x86_64", 0xAA64: "aarch64"}
        else:
            raise ValueError(f"native release requires a compiled Windows/Linux image: {source}")
    if machine not in architectures:
        raise ValueError(f"unsupported native {platform} CPU architecture: {machine:#x}")
    return platform, architectures[machine]
