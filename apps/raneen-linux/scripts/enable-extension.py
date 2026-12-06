"""Add a GNOME Shell extension to `enabled-extensions` without the shell's help.

`gnome-extensions enable` asks the running shell, which on Wayland does not
know about an extension installed since login and so refuses. Writing the
setting directly is what the shell would have done; it takes effect at the
next login, when the shell scans for extensions. Idempotent.
"""

import ast
import subprocess
import sys

KEY = ["org.gnome.shell", "enabled-extensions"]


def main() -> int:
    uuid = sys.argv[1]
    raw = subprocess.check_output(["gsettings", "get", *KEY], text=True)
    # An empty list prints as "@as []"; the type prefix is not Python.
    enabled = ast.literal_eval(raw.replace("@as ", "").strip())
    if uuid not in enabled:
        subprocess.run(["gsettings", "set", *KEY, str(enabled + [uuid])], check=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
