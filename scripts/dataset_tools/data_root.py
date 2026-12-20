"""Where recorded datasets live: --data-root, else $ASAP_DATASETS, else datasets/ in the current directory."""

import os
import sys

ENV = "ASAP_DATASETS"


def default():
    return os.environ.get(ENV) or "datasets"


def existing(path, root):
    if not os.path.exists(path):
        sys.exit(f"{os.path.relpath(path, root)} not found under data root {root} "
                 f"(set it with --data-root or {ENV})")
    return path
