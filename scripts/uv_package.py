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
    version = re.search(r'^version = "(.+)"', Path("Cargo.toml").read_text(), re.M)[1]
    info = f"whisperer-{version}.dist-info"
    files = {
        f"whisperer-{version}.data/scripts/whisperer": program(version),
        f"{info}/METADATA": f"Metadata-Version: 2.1\nName: whisperer\nVersion: {version}\n".encode(),
        f"{info}/WHEEL": b"Wheel-Version: 1.0\nGenerator: whisperer\nRoot-Is-Purelib: false\nTag: py3-none-any\n",
    }
    record = "".join(f"{name},sha256={digest(data)},{len(data)}\n" for name, data in files.items())
    files[f"{info}/RECORD"] = f"{record}{info}/RECORD,,\n".encode()
    wheel = f"whisperer-{version}-py3-none-any.whl"
    with zipfile.ZipFile(Path(wheel_directory, wheel), "w", zipfile.ZIP_DEFLATED) as z:
        for name, data in files.items():
            z.writestr(name, data)
    return wheel


def digest(data):
    return base64.urlsafe_b64encode(hashlib.sha256(data).digest()).rstrip(b"=").decode()


def program(version):
    """The program for this Mac, after checking that it runs."""
    # Asked this way because a Python for Intel calls every Mac x86_64.
    arm = subprocess.run(["/usr/sbin/sysctl", "-n", "hw.optional.arm64"], capture_output=True, text=True).stdout
    arch, mac = ("aarch64", "Apple silicon") if arm.strip() == "1" else ("x86_64", "Intel")
    archive = Path("dist", f"whisperer-{arch}-apple-darwin.tar.gz")
    if not archive.is_file():
        if not archive.parent.is_dir():
            raise SystemExit("only release tags (vX.Y.Z) can be installed with uv; use scripts/install.sh")
        raise SystemExit(f"there is no whisperer {version} for {mac} Macs; nothing was changed")
    with tempfile.TemporaryDirectory() as tmp, tarfile.open(archive) as tar:
        file = Path(tmp, "whisperer")
        file.write_bytes(tar.extractfile("whisperer").read())
        file.chmod(0o755)
        try:
            ran = subprocess.run([file, "--version"], capture_output=True, text=True, timeout=60)
            said = ran.stdout.strip() or ran.stderr.strip() or f"exit {ran.returncode}"
        except (OSError, subprocess.TimeoutExpired) as e:
            said = e
        if said != f"whisperer {version}":
            raise SystemExit(f"whisperer {version} does not run on this Mac ({said}); nothing was changed")
        return file.read_bytes()
