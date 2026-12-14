"""Forward legacy Codex lifecycle events to the bundled native handler."""
import os
from pathlib import Path
import subprocess
import sys


def main():
    executable = Path(__file__).resolve().parents[1] / "bin" / "agyrs.exe"
    env = os.environ.copy()
    data_root = Path(env["LOCALAPPDATA"]) / "agyrs-codex"
    env["AGYRS_IPC_DIR"] = str(data_root / "ipc")
    env["AGYRS_PLUGIN_DATA"] = str(data_root / "data")
    env["AGYRS_HOST_PROFILE"] = "codex"
    # Preserve the entire event, including failed tool responses and multi-file edits.
    return subprocess.run(
        [executable, "hook-codex"],
        stdin=sys.stdin.buffer,
        stdout=sys.stdout.buffer,
        env=env,
        timeout=45,
        creationflags=subprocess.CREATE_NO_WINDOW,
    ).returncode


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (OSError, KeyError, subprocess.SubprocessError) as exc:
        sys.stderr.buffer.write(
            f"agyrs hook failed: {exc}\n".encode("utf-8", errors="replace")
        )
        sys.exit(1)
