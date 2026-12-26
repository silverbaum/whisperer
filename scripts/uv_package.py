"""What `uv tool install git+URL@vX.Y.Z` builds, which is how whisperer 0.9 and older (Python) update.

The package is just the native program, which every release tag has in dist/ (see release.sh), so
the update needs nothing but the access to the repository that it has already used.

It must fail early or not at all: uv first asks for the package's metadata, then removes the
installed version, then builds. So pyproject.toml calls the version dynamic and there is no
prepare_metadata_for_build_wheel here: uv has to build the package to learn the version, and
one that can't be built or doesn't run on this Mac leaves the old whisperer alone.
"""

import base64
import hashlib
import re
import subprocess
import tarfile
import tempfile
import zipfile
from pathlib import Path


def build_wheel(wheel_directory, config_settings=None, metadata_directory=None):
    version = package_version(Path("Cargo.toml").read_text())
    script = f"whisperer-{version}.data/scripts/whisperer"
    info = f"whisperer-{version}.dist-info"
    files = {
        script: program(version),
        f"{info}/METADATA": (
            f"Metadata-Version: 2.1\nName: whisperer\nVersion: {version}\nRequires-Python: >=3.9\n".encode()
        ),
        f"{info}/WHEEL": b"Wheel-Version: 1.0\nGenerator: whisperer\nRoot-Is-Purelib: false\nTag: py3-none-any\n",
    }
    record = "".join(f"{name},sha256={digest(data)},{len(data)}\n" for name, data in files.items())
    files[f"{info}/RECORD"] = f"{record}{info}/RECORD,,\n".encode()
    wheel = f"whisperer-{version}-py3-none-any.whl"
    with zipfile.ZipFile(Path(wheel_directory, wheel), "w", zipfile.ZIP_DEFLATED) as z:
        for name, data in files.items():
            entry = zipfile.ZipInfo(name)
            entry.external_attr = (0o100755 if name == script else 0o100644) << 16
            z.writestr(entry, data, compress_type=zipfile.ZIP_DEFLATED)
    return wheel


def package_version(cargo_toml):
    package = re.search(r"^\[package\](.*?)(?=^\[|\Z)", cargo_toml, re.M | re.S)
    version = package and re.search(r'^version = "([^"]+)"', package[1], re.M)
    if not version:
        raise SystemExit("no version in Cargo.toml")
    return version[1]


def digest(data):
    return base64.urlsafe_b64encode(hashlib.sha256(data).digest()).rstrip(b"=").decode()


def program(version):
    """The program for this Mac, after checking that it runs."""
    # Asked this way because a Python for Intel calls every Mac x86_64.
    try:
        arm = subprocess.run(["/usr/sbin/sysctl", "-n", "hw.optional.arm64"], capture_output=True, text=True).stdout
    except OSError:
        raise SystemExit("whisperer currently supports macOS only") from None
    arch, mac = ("aarch64", "Apple silicon") if arm.strip() == "1" else ("x86_64", "Intel")
    archive = Path("dist", f"whisperer-{arch}-apple-darwin.tar.gz")
    if not archive.is_file():
        if not archive.parent.is_dir():
            raise SystemExit("only release tags (vX.Y.Z) can be installed with uv; use scripts/install.sh")
        raise SystemExit(f"there is no whisperer {version} for {mac} Macs; nothing was changed")
    with tempfile.TemporaryDirectory() as tmp, tarfile.open(archive) as tar:
        file = Path(tmp, "whisperer")
        try:
            member = tar.getmember("whisperer")
        except KeyError:
            member = None
        if member is None or not member.isfile():
            raise SystemExit(f"{archive} does not contain the whisperer program; nothing was changed")
        file.write_bytes(tar.extractfile(member).read())
        file.chmod(0o755)
        try:
            ran = subprocess.run([file, "--version"], capture_output=True, text=True, timeout=60)
            said = ran.stdout.strip() or ran.stderr.strip()
            runs = ran.returncode == 0 and said == f"whisperer {version}"
            if ran.returncode != 0:
                said = f"exit {ran.returncode}: {said}"
        except (OSError, subprocess.TimeoutExpired) as e:
            runs, said = False, e
        if not runs:
            raise SystemExit(f"whisperer {version} does not run on this Mac ({said}); nothing was changed")
        return file.read_bytes()
