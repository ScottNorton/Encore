#!/usr/bin/env python3
"""Packs the libraries that Spotify's player, Soloist, needs on the speaker.

Soloist comes straight from Spotify and is not part of Encore. It expects a normal Linux with
glibc, which the Invoke doesn't have, so Encore brings:

  - Debian's glibc and C++ libraries, unmodified (see LEGAL.md for their licences and sources),
  - Debian's list of certificate authorities,
  - Encore's own stand-in for libpulse, through which Soloist hands its sound over (encore-pulse).

The result, build/spotify-runtime/runtime.tar.gz, becomes part of the Encore program (see
encore/crates/encore-firmware/build.rs). `make encore` runs this script by itself.

  build_spotify_runtime.py                  build the stand-in, then pack
  build_spotify_runtime.py --library FILE   pack with a stand-in that is already built
"""
import argparse
import gzip
import hashlib
import io
import lzma
import os
import re
import shutil
import struct
import subprocess
import sys
import tarfile
import urllib.request

REPO = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
OUT = os.path.join(REPO, "build", "spotify-runtime")
PULSE = os.path.join(REPO, "encore", "crates", "encore-pulse", "src")
TARGET = "armv7-unknown-linux-gnueabihf"
# The oldest glibc the stand-in should run with. Debian's is newer.
GLIBC = "2.34"
MB = 1 << 20

# Debian 13 packages with the checksums Debian publishes. To update one, take the new name and
# checksum from https://packages.debian.org, and a day on which snapshot.debian.org has it.
SNAPSHOT = "https://snapshot.debian.org/archive/{}/20261215T000000Z/pool/{}"
DEBIAN = [
    ("debian-security", "updates/main/g/glibc/libc6_2.41-12+deb13u6_armhf.deb",
     "9ee31e08c0f49c731883c22ea9ae94019bae6a751114afd66a2facbf50e6f6b6"),
    ("debian", "main/g/gcc-14/libgcc-s1_14.2.0-19_armhf.deb",
     "25910c3a0bce3985e388de445244578b7922dc670c9bba1c8673779b89447873"),
    ("debian", "main/g/gcc-14/libstdc++6_14.2.0-19_armhf.deb",
     "9c82eecc30961a3da3e062c0dba8ce076736059f4b8e7794c803985e75aea48b"),
    ("debian", "main/g/gcc-14/libatomic1_14.2.0-19_armhf.deb",
     "e4a4dc17913ded43f2a8571f9c8c214d05534632fc5a41705d6b39acd8d5f4a4"),
    ("debian", "main/c/ca-certificates/ca-certificates_20250419+deb13u1_all.deb",
     "c10585ac22c7f617a73d394eea29ba71d0356f350ae973b19043d1b017f80f54"),
]
LOADER = "ld-linux-armhf.so.3"
STAND_IN = "libpulse.so.0"
# What Soloist needs, and the small remains of glibc's former libraries, which programs still ask
# for depending on how they were built.
LIBRARIES = {
    LOADER, "libc.so.6", "libm.so.6", "libgcc_s.so.1", "libstdc++.so.6", "libatomic.so.1",
    "libdl.so.2", "libpthread.so.0", "librt.so.1", "libresolv.so.2", "libutil.so.1", "libanl.so.1",
}


class Refused(Exception):
    pass


# ---- Fetching ------------------------------------------------------------------------------------

class OnlyHttps(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        if not newurl.startswith("https://"):
            raise Refused(f"redirected to an address without HTTPS: {newurl}")
        return super().redirect_request(req, fp, code, msg, headers, newurl)


def fetch(archive, path, checksum):
    """A Debian package, from the cache or from Debian. Its checksum always decides."""
    name = path.rsplit("/", 1)[1]
    cached = os.path.join(OUT, "cache", name)
    if os.path.isfile(cached):
        with open(cached, "rb") as f:
            data = f.read()
        if hashlib.sha256(data).hexdigest() == checksum:
            return data
    problem = None
    for _ in range(3):
        try:
            with urllib.request.build_opener(OnlyHttps).open(SNAPSHOT.format(archive, path), timeout=60) as r:
                data = r.read(16 * MB + 1)
        except OSError as e:
            problem = e
            continue
        if hashlib.sha256(data).hexdigest() != checksum:
            raise Refused(f"{name} doesn't match Debian's checksum")
        print(f"  fetched {name}")
        os.makedirs(os.path.dirname(cached), exist_ok=True)
        with open(cached, "wb") as f:
            f.write(data)
        return data
    raise Refused(f"{name} can't be fetched: {problem}")


def deb_files(deb):
    """Every regular file in a Debian package, as (path, content)."""
    if deb[:8] != b"!<arch>\n":
        raise Refused("not a Debian package")
    at = 8
    while at + 60 <= len(deb):
        name, size = deb[at:at + 16].decode("ascii").strip().rstrip("/"), int(deb[at + 48:at + 58])
        if name == "data.tar.xz":
            tar = lzma.LZMADecompressor().decompress(deb[at + 60:at + 60 + size], max_length=100 * MB)
            with tarfile.open(fileobj=io.BytesIO(tar)) as t:
                for m in t:
                    if m.isreg():
                        yield m.name.lstrip("./"), t.extractfile(m).read()
            return
        at += 60 + size + size % 2
    raise Refused("the Debian package has no data")


# ---- Looking inside libraries --------------------------------------------------------------------

class Library:
    """The parts of a 32-bit ARM library that matter here."""

    def __init__(self, data):
        self.data = data
        if data[:6] != b"\x7fELF\x01\x01" or struct.unpack_from("<H", data, 18)[0] != 40:
            raise Refused("not a 32-bit ARM library")
        start, = struct.unpack_from("<I", data, 32)
        size, count = struct.unpack_from("<HH", data, 46)
        # Each section: name, type, flags, address, offset, size, link, info, alignment, entry size.
        self.sections = [struct.unpack_from("<10I", data, start + i * size) for i in range(count)]
        self.needs, self.name = [], None
        for section in self.of_type(6):  # dynamic
            for i in range(0, section[5], 8):
                tag, value = struct.unpack_from("<iI", data, section[4] + i)
                if tag == 1:
                    self.needs.append(self.text(section[6], value))
                elif tag == 14:
                    self.name = self.text(section[6], value)

    def of_type(self, kind):
        return [s for s in self.sections if s[1] == kind]

    def text(self, table, at):
        start = self.sections[table][4] + at
        return self.data[start:self.data.index(b"\0", start)].decode("ascii")

    def exports(self):
        found = set()
        for section in self.of_type(11):  # dynamic symbols
            for i in range(0, section[5], 16):
                name, _, _, info, _, index = struct.unpack_from("<IIIBBH", self.data, section[4] + i)
                if index and info >> 4 in (1, 2):  # defined here, and global or weak
                    found.add(self.text(section[6], name))
        return found

    def glibc(self):
        """The newest glibc this library asks for."""
        wanted = re.findall(rb"\0GLIBC_(\d+)\.(\d+)(?=\0)", self.data)
        return max(((int(a), int(b)) for a, b in wanted), default=(0, 0))


def check(libraries):
    """Everything has to be there, and fit together."""
    missing = LIBRARIES - set(libraries)
    if missing:
        raise Refused("Debian's packages lack " + ", ".join(sorted(missing)))
    for name, library in libraries.items():
        absent = [n for n in library.needs if n not in libraries]
        if absent:
            raise Refused(f"{name} needs {', '.join(absent)}")
    newest = libraries["libc.so.6"].glibc()
    for name, library in libraries.items():
        if library.glibc() > newest:
            raise Refused(f"{name} needs a newer glibc than {newest}")


def functions():
    """The functions the stand-in is supposed to have, read from its source."""
    names = set()
    for file in os.listdir(PULSE):
        with open(os.path.join(PULSE, file), encoding="utf-8") as f:
            names |= set(re.findall(r'#\[no_mangle\]\s+pub (?:unsafe )?extern "C" fn (\w+)', f.read()))
    return names


# ---- Building ------------------------------------------------------------------------------------

def build_stand_in():
    env = dict(os.environ)
    subprocess.run(["rustup", "target", "add", TARGET], cwd=os.path.join(REPO, "encore"),
                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=False)
    options = ["-p", "encore-pulse", "--profile", "runtime"]
    if shutil.which("cargo-zigbuild"):
        command = ["cargo", "zigbuild", *options, "--target", f"{TARGET}.{GLIBC}"]
    else:
        command = ["cargo", "build", *options, "--target", TARGET]
        env.setdefault("CARGO_TARGET_ARMV7_UNKNOWN_LINUX_GNUEABIHF_LINKER", "arm-linux-gnueabihf-gcc")
    if subprocess.run(command, cwd=os.path.join(REPO, "encore"), env=env, check=False).returncode:
        raise Refused("encore-pulse didn't build")
    target = env.get("CARGO_TARGET_DIR", os.path.join(REPO, "encore", "target"))
    return os.path.join(target, TARGET, "runtime", "libencore_pulse.so")


def collect(stand_in):
    libraries, authorities = {}, []
    for package in DEBIAN:
        for path, content in deb_files(fetch(*package)):
            if path.startswith("usr/lib/") and ".so" in path and content[:4] == b"\x7fELF":
                library = Library(content)
                if library.name in LIBRARIES:
                    libraries[library.name] = library
            elif path.startswith("usr/share/ca-certificates/") and path.endswith(".crt"):
                if not content.startswith(b"-----BEGIN CERTIFICATE-----"):
                    raise Refused(f"{path} is not a certificate")
                authorities.append(content.strip() + b"\n")
    if len(authorities) < 50:
        raise Refused(f"only {len(authorities)} certificate authorities")
    with open(stand_in, "rb") as f:
        ours = Library(f.read())
    if ours.name != STAND_IN:
        raise Refused(f"the stand-in calls itself {ours.name}")
    lacking = functions() - ours.exports()
    if lacking or not functions():
        raise Refused("the stand-in lacks " + ", ".join(sorted(lacking)))
    libraries[STAND_IN] = ours
    check(libraries)
    files = {f"rt/{name}": library.data for name, library in libraries.items()}
    files["etc/ssl/certs/ca-certificates.crt"] = b"".join(authorities)
    return files


def pack(files):
    """The same files always make the same archive."""
    tar = io.BytesIO()
    with tarfile.open(fileobj=tar, mode="w", format=tarfile.USTAR_FORMAT) as t:
        for path in sorted(files):
            entry = tarfile.TarInfo(path)
            entry.size = len(files[path])
            entry.mode = 0o755 if path.startswith("rt/") else 0o644
            t.addfile(entry, io.BytesIO(files[path]))
    packed = io.BytesIO()
    with gzip.GzipFile(filename="", fileobj=packed, mode="wb", compresslevel=9, mtime=0) as z:
        z.write(tar.getvalue())
    return packed.getvalue()


def main():
    a = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    a.add_argument("--library", help="an encore-pulse library for the speaker that is already built")
    a = a.parse_args()
    print("=== Packing the libraries for Spotify's player ===")
    try:
        files = collect(a.library or build_stand_in())
    except (Refused, OSError) as e:
        sys.exit(f"ERROR: {e}\nTo build Encore without Spotify: SKIP_SPOTIFY=1 make encore")
    data, path = pack(files), os.path.join(OUT, "runtime.tar.gz")
    old = b""
    if os.path.isfile(path):
        with open(path, "rb") as f:
            old = f.read()
    if data != old:  # or cargo would build Encore again for nothing
        os.makedirs(OUT, exist_ok=True)
        with open(path, "wb") as f:
            f.write(data)
    unpacked = sum(map(len, files.values()))
    print(f"=== {len(files)} files, {unpacked / MB:.1f} MB, packed {len(data) / MB:.1f} MB: {path} ===")


if __name__ == "__main__":
    main()
