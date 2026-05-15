from __future__ import annotations

import os
import sys


if getattr(sys, "frozen", False):
    bundle_dir = getattr(sys, "_MEIPASS", None)
    if bundle_dir:
        os.environ["PATH"] = bundle_dir + os.pathsep + os.environ.get("PATH", "")
