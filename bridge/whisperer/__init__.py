"""Moves a whisperer installed with uv (0.9 and older, written in Python) to the native program.

Those versions update themselves with `uv tool install git+URL@newest-tag`, which gives them this
package. The first start runs scripts/install.sh, which removes this package again, and then
becomes the program it installed.
"""

# Everything is imported up front: the script deletes this package while it runs.
import os
import subprocess
import sys
from pathlib import Path


def main() -> None:
    script = (Path(__file__).parent / "install.sh").read_text()
    print("whisperer is now a native program; installing it…", file=sys.stderr, flush=True)
    # stdout belongs to the command being run, e.g. `whisperer mcp`. The script is an argument
    # because it takes nothing from stdin, which belongs to the command as well.
    done = subprocess.run(["/bin/sh", "-c", script, "install.sh"], stdin=subprocess.DEVNULL, stdout=2)
    if done.returncode:
        sys.exit(done.returncode if done.returncode > 0 else 1)
    program = os.path.join(os.environ.get("WHISPERER_BIN_DIR") or os.path.expanduser("~/.local/bin"), "whisperer")
    os.execv(program, [program, *sys.argv[1:]])
