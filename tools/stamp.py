"""Add the HD820 Windows resources to a staging copy before signing.

Run on Windows with Python 3.10 or newer. No compiler or Python packages
are required. The input stays intact if updating or verifying resources fails.
"""

import argparse
import ctypes as ct
from ctypes import wintypes as wt
import os
from pathlib import Path
import re
import shutil
from struct import pack, unpack_from
import tempfile

ROOT = Path(__file__).resolve().parents[1]
VERSION = "4.1.0-preview.1"
NUMERIC = (4, 1, 0, 1)
PRODUCT = "HD820 5.1 Assistant"

MANIFEST = f"""<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <assemblyIdentity name="HD820.GameBridge" type="win32" processorArchitecture="amd64"
      version="{'.'.join(str(v) for v in NUMERIC)}"/>
  <description>{PRODUCT}</description>
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security><requestedPrivileges>
      <requestedExecutionLevel level="asInvoker" uiAccess="false"/>
    </requestedPrivileges></security>
  </trustInfo>
  <dependency><dependentAssembly>
    <assemblyIdentity type="win32" name="Microsoft.Windows.Common-Controls"
        version="6.0.0.0" processorArchitecture="*" publicKeyToken="6595b64144ccf1df" language="*"/>
  </dependentAssembly></dependency>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2, PerMonitor</dpiAwareness>
    </windowsSettings>
  </application>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application><supportedOS Id="{{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}}"/></application>
  </compatibility>
</assembly>
""".encode("utf-8")


def wide(text):
    return (text + "\0").encode("utf-16-le")


def align(data):
    return data + b"\0" * (-len(data) % 4)


def block(key, value=b"", children=(), text=True):
    # The version format uses UTF-16 code-unit counts for text, bytes for
    # binary data and DWORD alignment before values and nested structures.
    data = align(pack("<HHH", 0, len(value) // (2 if text else 1), int(text)) + wide(key)) + value
    for child in children:
        data = align(data) + child
    return pack("<H", len(data)) + data[2:]


def version_resource(filename):
    ms = NUMERIC[0] << 16 | NUMERIC[1]
    ls = NUMERIC[2] << 16 | NUMERIC[3]
    # VS_FIXEDFILEINFO, prerelease flag, NT Win32 application.
    fixed = pack("<13I", 0xFEEF04BD, 0x10000, ms, ls, ms, ls, 0x3F, 2, 0x40004, 1, 0, 0, 0)
    strings = {
        "FileDescription": "HD820 游戏 5.1 助手",
        "FileVersion": VERSION,
        "InternalName": "hd820",
        "OriginalFilename": filename,
        "ProductName": PRODUCT,
        "ProductVersion": VERSION,
    }
    table = block("080404b0", children=[block(k, wide(v)) for k, v in strings.items()])
    translation = block("Translation", pack("<HH", 0x0804, 1200), text=False)
    return block("VS_VERSION_INFO", fixed, [
        block("StringFileInfo", children=[table]),
        block("VarFileInfo", children=[translation]),
    ], text=False)


def resources(filename):
    ico = (ROOT / "assets" / "icon.ico").read_bytes()
    reserved, kind, count = unpack_from("<HHH", ico)
    if reserved or kind != 1 or not 1 <= count <= 256:
        raise ValueError("Invalid ICO header")
    group = ico[:6]
    items = {}
    for number in range(1, count + 1):
        entry = 6 + (number - 1) * 16
        size, offset = unpack_from("<II", ico, entry + 8)
        if not size or offset < 6 + count * 16 or offset + size > len(ico):
            raise ValueError("Invalid ICO entry")
        # RT_GROUP_ICON entries use a 16-bit RT_ICON ID in place of the offset.
        group += ico[entry:entry + 12] + pack("<H", number)
        items[3, number] = ico[offset:offset + size]
    items[14, 1] = group
    items[16, 1] = version_resource(filename)
    items[24, 1] = MANIFEST
    return items


def check_pe(target):
    with target.open("rb") as exe:
        dos = exe.read(64)
        if dos[:2] != b"MZ":
            raise ValueError("Not a Windows executable")
        exe.seek(unpack_from("<I", dos, 60)[0])
        header = exe.read(264)
    if header[:6] != b"PE\0\0\x64\x86" or header[24:26] != b"\x0b\x02":
        raise ValueError("Expected an AMD64 PE32+ executable")
    if any(unpack_from("<II", header, 24 + 112 + 4 * 8)):
        raise ValueError("Stamp the unsigned staging copy before signing")


def bind(lib, name, result, *args):
    fn = getattr(lib, name)
    fn.restype = result
    fn.argtypes = args
    return fn


def checked(value):
    if not value:
        raise ct.WinError(ct.get_last_error())
    return value


def update_and_verify(path, items):
    kernel = ct.WinDLL("kernel32", use_last_error=True)
    ptr, handle, word = ct.c_void_p, wt.HANDLE, wt.WORD
    begin = bind(kernel, "BeginUpdateResourceW", handle, wt.LPCWSTR, wt.BOOL)
    update = bind(kernel, "UpdateResourceW", wt.BOOL, handle, ptr, ptr, word, ptr, wt.DWORD)
    end = bind(kernel, "EndUpdateResourceW", wt.BOOL, handle, wt.BOOL)
    load = bind(kernel, "LoadLibraryExW", handle, wt.LPCWSTR, handle, wt.DWORD)
    find = bind(kernel, "FindResourceExW", handle, handle, ptr, ptr, word)
    size = bind(kernel, "SizeofResource", wt.DWORD, handle, handle)
    read = bind(kernel, "LoadResource", handle, handle, handle)
    lock = bind(kernel, "LockResource", ptr, handle)
    free = bind(kernel, "FreeLibrary", wt.BOOL, handle)

    session = checked(begin(str(path), False))
    try:
        for (kind, number), data in items.items():
            checked(update(session, kind, number, 0, data, len(data)))
    except BaseException:
        end(session, True)
        raise
    checked(end(session, False))

    # LOAD_LIBRARY_AS_DATAFILE | LOAD_LIBRARY_AS_IMAGE_RESOURCE. Do not run
    # the executable, load imports, start an audio stream or change routing.
    module = checked(load(str(path), None, 0x22))
    try:
        for (kind, number), data in items.items():
            record = checked(find(module, kind, number, 0))
            length = checked(size(module, record))
            address = checked(lock(checked(read(module, record))))
            if length != len(data) or ct.string_at(address, length) != data:
                raise ValueError(f"Resource verification failed for {kind}/{number}")
    finally:
        checked(free(module))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path, help="unsigned Windows release staging copy")
    target = parser.parse_args().exe.absolute()
    if os.name != "nt":
        parser.error("Windows is required")
    if target.suffix.lower() != ".exe" or target.is_symlink() or not target.is_file():
        parser.error("Expected a regular .exe staging file")
    if target.stat().st_nlink != 1:
        parser.error("Make a standalone copy before stamping")
    cargo = (ROOT / "Cargo.toml").read_text(encoding="utf-8")
    if not re.search(rf'^version\s*=\s*"{re.escape(VERSION)}"\s*$', cargo, re.M):
        parser.error("Update the resource version to match Cargo.toml")
    check_pe(target)
    items = resources(target.name)
    with tempfile.TemporaryDirectory(prefix=".stamp-", dir=target.parent) as temp:
        copy = Path(temp) / target.name
        shutil.copyfile(target, copy)
        update_and_verify(copy, items)
        check_pe(copy)
        os.replace(copy, target)
    print(f"HD820 {VERSION} OK ({len(items) - 3} icons, manifest, version)")


if __name__ == "__main__":
    main()
