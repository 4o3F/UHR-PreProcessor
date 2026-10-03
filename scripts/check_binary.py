#!/usr/bin/env python3
"""Reject artifacts linked against an unexpected GDAL ABI or newer glibc."""
import re
import subprocess
import sys


def main():
    binary, maximum, gdal_soname = sys.argv[1:]
    dynamic = subprocess.check_output(["readelf", "-d", binary], text=True)
    needed = re.findall(r"\(NEEDED\).*\[(.*?)\]", dynamic)
    assert gdal_soname in needed, needed
    assert "libsqlite3.so.0" in needed, needed
    assert "libc.so.6" in needed, needed
    assert not re.search(r"\((?:RPATH|RUNPATH)\)", dynamic), dynamic
    header = subprocess.check_output(["readelf", "-h", binary], text=True)
    assert "Advanced Micro Devices X86-64" in header, header
    versions = subprocess.check_output(["readelf", "--version-info", binary], text=True)
    required = [tuple(map(int, version.split("."))) for version in re.findall(r"\bGLIBC_([0-9]+(?:\.[0-9]+)+)\b", versions)]
    assert required, "ELF does not declare glibc requirements"
    assert "GLIBC_PRIVATE" not in versions, versions
    assert max(required) <= tuple(map(int, maximum.split("."))), max(required)
    linked = subprocess.check_output(["ldd", binary], text=True)
    assert "not found" not in linked, linked
    print(f"dynamic GDAL={gdal_soname}, SQLite=libsqlite3.so.0, maximum required GLIBC={'.'.join(map(str, max(required)))}")


if __name__ == "__main__":
    main()
