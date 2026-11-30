import importlib
import json
import os
import pkgutil

REPO = os.path.dirname(os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__)))))
WORKLOADS = os.path.join(REPO, "aqpbm-usecase", "workloads")


def load():
    found = {}
    for info in pkgutil.iter_modules(__path__):
        module = importlib.import_module(f"{__name__}.{info.name}")
        found[module.ID] = module
    return dict(sorted(found.items()))


def spec_of(module):
    with open(os.path.join(WORKLOADS, module.CASE["spec"])) as f:
        return json.load(f)


def use_case_of(spec):
    for module in load().values():
        stem = os.path.splitext(module.CASE["spec"])[0]
        if spec["name"] == stem or spec["name"].startswith(stem + "_real"):
            return module.CASE["use_case"]
    return spec["name"]


def promql(query):
    return next(text["text"] for text in query["texts"] if text["language"] == "PromQl")
