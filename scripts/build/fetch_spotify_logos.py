#!/usr/bin/env python3
"""Fetches Spotify's logo, which the dashboard shows wherever it shows something from Spotify.

Spotify requires that. But its permission to use the logo can't be passed on, while Encore's
licence lets everyone copy and change what is in this repository. So the logo is no part of it.
Whoever builds Encore gets the files from Spotify, under Spotify's Developer Terms
(https://developer.spotify.com/terms) and its Branding Guidelines
(https://developer.spotify.com/documentation/design). The files must not be changed.

`make encore` and `make app-dist` run this script by themselves. Without the files, the dashboard
shows the word "Spotify". That does for trying things out, but not for a release.

  fetch_spotify_logos.py              fetch what is missing. If that fails, say so and go on
  fetch_spotify_logos.py --required   the same, but fail
"""
import argparse
import hashlib
import io
import os
import sys
import zipfile

from build_spotify_runtime import REPO, Refused, download

FOLDER = os.path.join(REPO, "encore", "web", "branding")
SOURCE = "https://developer.spotify.com/images/guidelines/design/"
# The files in Spotify's packages with their checksums, and what they are called here.
PACKAGES = {
    "2024-spotify-full-logo.zip": [
        ("Full_Logo_White_RGB.svg", "spotify-logo-white.svg",
         "31cdfcdd58d3533a32d287267a1c404f376749b1fc4da99e4baa2233684f053c"),
        ("Full_Logo_Black_RGB.svg", "spotify-logo-black.svg",
         "b91219c14405166e3667deb7f250df4b939a8a5dbc8460ee9525a75672ba9ec5"),
    ],
    "2024-spotify-logo-icon.zip": [
        ("Primary_Logo_White_RGB.svg", "spotify-icon-white.svg",
         "8929d148f54cede78f0f36ce90df815e5ea5e5559e7faeccad3669302ef2daa1"),
        ("Primary_Logo_Black_RGB.svg", "spotify-icon-black.svg",
         "5595afea0e6f009b1dd8529511204d0fd5ca035e49c85409d1697063b3c27a05"),
    ],
}


def matches(data, checksum):
    return hashlib.sha256(data).hexdigest() == checksum


def is_there(name, checksum):
    try:
        with open(os.path.join(FOLDER, name), "rb") as f:
            return matches(f.read(), checksum)
    except FileNotFoundError:
        return False


def fetch(package, files):
    """Takes the files out of one of Spotify's packages."""
    with zipfile.ZipFile(io.BytesIO(download(SOURCE + package))) as z:
        for theirs, ours, checksum in files:
            data = z.read(theirs)
            if not matches(data, checksum):
                raise Refused(
                    f"Spotify has changed {theirs} in {package}. Look at the new one and at "
                    "Spotify's guidelines, then put its checksum into this script.")
            with open(os.path.join(FOLDER, ours), "wb") as f:
                f.write(data)
    print(f"  fetched {package}")


def main():
    a = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    a.add_argument("--required", action="store_true", help="fail if the logo can't be fetched")
    a = a.parse_args()
    print("=== Spotify's logo ===")
    try:
        for package, files in PACKAGES.items():
            if not all(is_there(ours, checksum) for _, ours, checksum in files):
                fetch(package, files)
    except (Refused, OSError, KeyError, zipfile.BadZipFile) as e:
        if a.required:
            sys.exit(f"ERROR: {e}")
        print(f"WARNING: {e}\nGoing on without Spotify's logo. Don't publish this build.", file=sys.stderr)
        return
    print("  It belongs to Spotify: https://developer.spotify.com/documentation/design")


if __name__ == "__main__":
    main()
