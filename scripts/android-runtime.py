#!/usr/bin/env python3
"""Build the on-device OpenCode runtime bundled into the Android APK.

The app is self-contained: no PC, no Termux, no remote server. It ships a small Alpine
rootfs plus the official `opencode` linux-arm64-musl binary, and starts the server on
127.0.0.1 through proot (which is what lets an Android app execute foreign Linux binaries:
proot itself is packaged as a native library, so SELinux allows executing it, and it maps
the guest binaries instead of exec'ing them).

Outputs, all consumed by `scripts/android-build.sh`:

  <assets>/opencode/base.tar              Alpine system + git + libs + CA certs (~26 MB)
  <assets>/opencode/opencode-bin          the opencode binary, kept outside the tar so a
                                          version bump only replaces this one file
  <assets>/opencode/version.txt           base/bin fingerprints the app compares at boot
  <assets>/opencode/proot/libtalloc.so.2  proot's bionic dependencies
  <assets>/opencode/proot/libandroid-shmem.so
  <jni>/libproot.so                       proot itself (extracted to nativeLibraryDir)
  <jni>/libproot-loader.so                proot's static loader
  <jni>/libproot-loader32.so              32-bit loader (unused on arm64, proot wants it)

Usage:
  android-runtime.py --work DIR --assets DIR --jni DIR [--opencode v2.4.5]
"""
from __future__ import annotations

import argparse
import gzip
import hashlib
import io
import lzma
import os
import sys
import tarfile
import urllib.parse
import urllib.request

ALPINE_BRANCH = "v3.24"
ALPINE_REPO = f"https://dl-cdn.alpinelinux.org/alpine/{ALPINE_BRANCH}/main/aarch64"
MINIROOTFS = (
    f"https://dl-cdn.alpinelinux.org/alpine/{ALPINE_BRANCH}/releases/aarch64/"
    "alpine-minirootfs-3.24.1-aarch64.tar.gz"
)
TERMUX_INDEX = (
    "https://packages.termux.dev/apt/termux-main/dists/stable/main/binary-aarch64/Packages"
)

# git plus its full https dependency closure, taken as alpine binaries (no cross build).
LIB_PACKAGES = [
    "pcre2",
    "zlib",
    "libexpat",
    "libcurl",
    "brotli-libs",
    "c-ares",
    "libssl3",
    "libcrypto3",
    "libidn2",
    "libunistring",
    "libpsl",
    "nghttp2-libs",
    "zstd-libs",
    "libgcc",
    "libstdc++",
]

# gcompat is the glibc shim: the pty native module embedded in the musl opencode build is
# linked against glibc, and without the shim preloaded `/pty` answers 500.
GCOMPAT_PACKAGES = ["gcompat", "libucontext", "musl-obstack"]


def log(msg: str) -> None:
    print(msg, flush=True)


def download(url: str, dest: str) -> str:
    if os.path.exists(dest) and os.path.getsize(dest) > 0:
        log(f"cached {os.path.basename(dest)} ({os.path.getsize(dest)} bytes)")
        return dest
    os.makedirs(os.path.dirname(dest), exist_ok=True)
    log(f"downloading {url}")
    tmp = dest + ".part"
    req = urllib.request.Request(url, headers={"User-Agent": "opencode-android-build"})
    with urllib.request.urlopen(req, timeout=120) as r, open(tmp, "wb") as f:
        while True:
            chunk = r.read(1 << 20)
            if not chunk:
                break
            f.write(chunk)
    os.replace(tmp, dest)
    log(f"  -> {os.path.basename(dest)} ({os.path.getsize(dest)} bytes)")
    return dest


def sha8(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()[:16]


def alpine_versions(work: str) -> dict[str, str]:
    """Package name -> current version, from APKINDEX (avoids pinned versions that upstream
    security rebuilds remove from the mirror)."""
    path = download(f"{ALPINE_REPO}/APKINDEX.tar.gz", os.path.join(work, "APKINDEX.tar.gz"))
    versions: dict[str, str] = {}
    with tarfile.open(path, "r:gz") as tar:
        for member in tar:
            if not member.name.endswith("APKINDEX"):
                continue
            data = tar.extractfile(member).read().decode("utf-8", "replace")
            name = ""
            for line in data.splitlines():
                if line.startswith("P:"):
                    name = line[2:].strip()
                elif line.startswith("V:") and name:
                    versions.setdefault(name, line[2:].strip())
    return versions


def alpine_package(work: str, versions: dict[str, str], pkg: str) -> str:
    version = versions.get(pkg)
    if not version:
        raise SystemExit(f"alpine package {pkg} is missing from APKINDEX")
    name = f"{pkg}-{version}.apk"
    return download(f"{ALPINE_REPO}/{urllib.parse.quote(name)}", os.path.join(work, name))


def termux_packages(work: str) -> dict[str, str]:
    """Package name -> Filename, from the termux Packages index."""
    path = download(TERMUX_INDEX, os.path.join(work, "termux-Packages"))
    found: dict[str, str] = {}
    name = ""
    with open(path, encoding="utf-8", errors="replace") as f:
        for line in f:
            if line.startswith("Package: "):
                name = line[len("Package: "):].strip()
            elif line.startswith("Filename: ") and name:
                found.setdefault(name, line[len("Filename: "):].strip())
    return found


def termux_deb(work: str, index: dict[str, str], pkg: str) -> str:
    filename = index.get(pkg)
    if not filename:
        raise SystemExit(f"termux package {pkg} is missing from Packages")
    url = "https://packages.termux.dev/apt/termux-main/" + filename
    return download(url, os.path.join(work, os.path.basename(filename)))


def ar_member(deb: str, prefix: str) -> bytes:
    """Return a member of a .deb (an `ar` archive), by name prefix."""
    with open(deb, "rb") as f:
        if f.read(8) != b"!<arch>\n":
            raise SystemExit(f"{deb}: not an ar archive")
        while True:
            header = f.read(60)
            if len(header) < 60:
                raise SystemExit(f"{deb}: member {prefix} not found")
            name = header[0:16].decode("ascii", "replace").strip().rstrip("/")
            size = int(header[48:58].decode("ascii", "replace").strip())
            data = f.read(size)
            if size % 2:
                f.read(1)
            if name.startswith(prefix):
                return data


def deb_file(deb: str, want: str) -> bytes:
    """Contents of the tar member of `deb` whose path ends with `want`."""
    blob = ar_member(deb, "data.tar")
    if blob[:2] == b"\x1f\x8b":
        blob = gzip.decompress(blob)
    elif blob[:6] == b"\xfd7zXZ\x00":
        blob = lzma.decompress(blob)
    base = os.path.basename(want)
    with tarfile.open(fileobj=io.BytesIO(blob), mode="r:") as tar:
        for member in tar:
            if not member.isfile():
                continue
            # Versioned payload names (libtalloc.so.2.5.0 for SONAME libtalloc.so.2).
            if member.name.endswith(want) or os.path.basename(member.name).startswith(base):
                return tar.extractfile(member).read()
    raise SystemExit(f"{deb}: {want} not found")


def merge_apk(out: tarfile.TarFile, apk: str, prefixes: tuple[str, ...], seen: set[str]) -> None:
    """Copy regular files and symlinks under `prefixes` from an alpine .apk into `out`."""
    with tarfile.open(apk, "r:gz") as tar:
        for member in tar:
            name = member.name[2:] if member.name.startswith("./") else member.name
            if not name.startswith(prefixes):
                continue
            if not (member.isfile() or member.issym()):
                continue
            if name in seen:
                continue
            seen.add(name)
            if member.isfile():
                out.addfile(member, tar.extractfile(member))
            else:
                out.addfile(member)


def add_bytes(out: tarfile.TarFile, name: str, data: bytes, mode: int) -> None:
    info = tarfile.TarInfo(name)
    info.size = len(data)
    info.mode = mode
    info.mtime = 0
    out.addfile(info, io.BytesIO(data))


def add_dir(out: tarfile.TarFile, name: str, mode: int) -> None:
    info = tarfile.TarInfo(name)
    info.type = tarfile.DIRTYPE
    info.mode = mode
    info.mtime = 0
    out.addfile(info)


def build_rootfs(work: str, assets: str, opencode_version: str) -> None:
    versions = alpine_versions(work)

    tarball = download(
        f"https://github.com/anomalyco/opencode/releases/download/{opencode_version}/"
        "opencode-linux-arm64-musl.tar.gz",
        os.path.join(work, f"opencode-{opencode_version}.tar.gz"),
    )
    bin_out = os.path.join(assets, "opencode-bin")
    os.makedirs(assets, exist_ok=True)
    if os.path.exists(bin_out) and os.path.exists(os.path.join(assets, "version.txt")):
        recorded = ""
        with open(os.path.join(assets, "version.txt"), encoding="utf-8") as f:
            for line in f:
                if line.startswith("opencode="):
                    recorded = line.strip().split("=", 1)[1]
        if recorded == opencode_version:
            log(f"opencode {opencode_version} already staged")
            return
    with tarfile.open(tarball, "r:gz") as tar:
        member = next(m for m in tar if m.isfile() and os.path.basename(m.name) == "opencode")
        with open(bin_out, "wb") as f:
            f.write(tar.extractfile(member).read())
    os.chmod(bin_out, 0o755)
    log(f"opencode binary: {os.path.getsize(bin_out)} bytes")

    base_out = os.path.join(assets, "base.tar")
    mini = download(MINIROOTFS, os.path.join(work, os.path.basename(MINIROOTFS)))
    git_apk = alpine_package(work, versions, "git")
    ca_apk = alpine_package(work, versions, "ca-certificates-bundle")
    lib_apks = [alpine_package(work, versions, pkg) for pkg in LIB_PACKAGES]
    extra_apks = [alpine_package(work, versions, pkg) for pkg in GCOMPAT_PACKAGES]

    seen: set[str] = set()
    with tarfile.open(base_out, "w") as out, tarfile.open(mini, "r:gz") as src:
        for member in src:
            # Normalise "./lib/x" to "lib/x" so later apk merges can dedupe against it.
            member.name = member.name[2:] if member.name.startswith("./") else member.name
            if member.isfile():
                out.addfile(member, src.extractfile(member))
                seen.add(member.name)
            else:
                out.addfile(member)
                seen.add(member.name)

        merge_apk(out, git_apk, ("usr/bin/", "usr/libexec/git-core/"), seen)
        for apk in lib_apks + extra_apks:
            merge_apk(out, apk, ("usr/lib/", "lib/", "usr/libexec/"), seen)

        # gcompat ships no libdl.so.2, but the pty module names it in DT_NEEDED.
        if "lib/libdl.so.2" not in seen:
            info = tarfile.TarInfo("lib/libdl.so.2")
            info.type = tarfile.SYMTYPE
            info.linkname = "libc.so.6"
            info.mode = 0o777
            info.mtime = 0
            out.addfile(info)

        with tarfile.open(ca_apk, "r:gz") as ca:
            for member in ca:
                if member.isfile() and member.name.endswith("etc/ssl/certs/ca-certificates.crt"):
                    add_bytes(
                        out,
                        "etc/ssl/certs/ca-certificates.crt",
                        ca.extractfile(member).read(),
                        0o644,
                    )
                    break

        # Created at runtime too, but a fresh extract should not lack them.
        add_bytes(out, "etc/resolv.conf", b"", 0o644)
        for d in ("tmp", "root", "workspace", "proc", "dev", "sys", "sdcard"):
            if d not in seen:
                add_dir(out, d, 0o1777 if d == "tmp" else 0o755)
                seen.add(d)

    base_hash, bin_hash = sha8(base_out), sha8(bin_out)
    with open(os.path.join(assets, "version.txt"), "w", encoding="utf-8") as f:
        f.write(f"base={base_hash}\nbin={bin_hash}\nopencode={opencode_version}\n")
    log(f"rootfs ready: base={base_hash} bin={bin_hash} ({os.path.getsize(base_out)} bytes)")


def build_proot(work: str, assets: str, jni: str) -> None:
    index = termux_packages(work)
    proot_deb = termux_deb(work, index, "proot")
    talloc_deb = termux_deb(work, index, "libtalloc")
    shmem_deb = termux_deb(work, index, "libandroid-shmem")

    os.makedirs(jni, exist_ok=True)
    proot_dir = os.path.join(assets, "proot")
    os.makedirs(proot_dir, exist_ok=True)

    files = {
        os.path.join(jni, "libproot.so"): deb_file(proot_deb, "usr/bin/proot"),
        os.path.join(jni, "libproot-loader.so"): deb_file(proot_deb, "proot/loader"),
        os.path.join(jni, "libproot-loader32.so"): deb_file(proot_deb, "proot/loader32"),
        os.path.join(proot_dir, "libtalloc.so.2"): deb_file(talloc_deb, "libtalloc.so.2"),
        os.path.join(proot_dir, "libandroid-shmem.so"): deb_file(shmem_deb, "libandroid-shmem.so"),
    }
    for path, data in files.items():
        with open(path, "wb") as f:
            f.write(data)
        os.chmod(path, 0o755)
        log(f"{os.path.relpath(path, work)}: {len(data)} bytes")


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--work", required=True, help="download cache directory")
    ap.add_argument("--assets", required=True, help="assets/opencode output directory")
    ap.add_argument("--jni", required=True, help="jniLibs/<abi> output directory")
    ap.add_argument("--opencode", default="v2.4.5", help="opencode release tag")
    args = ap.parse_args()

    os.makedirs(args.work, exist_ok=True)
    build_rootfs(args.work, args.assets, args.opencode)
    build_proot(args.work, args.assets, args.jni)


if __name__ == "__main__":
    main()
