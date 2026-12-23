import hashlib
import importlib
import json
import os
import pkgutil
import sys

REPO = os.path.dirname(os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__)))))
WORKLOADS = os.path.join(REPO, "usecase-study", "workloads")
sys.path.insert(0, os.path.join(REPO, "scripts"))

import named_parameters  # noqa: E402


def load():
    found = {}
    for info in pkgutil.iter_modules(__path__):
        module = importlib.import_module(f"{__name__}.{info.name}")
        found[module.ID] = module
    return dict(sorted(found.items()))


def all_parameters():
    return {name: parameter for module in load().values() for name, parameter in module.PARAMETERS.items()}


def add_rule_parameter_argument(parser, use_case=None):
    """--rule-parameter, with the parameters of one use case or of every use case listed in --help."""
    parser.formatter_class = named_parameters.HelpFormatter
    modules = {case_id: module for case_id, module in load().items() if use_case in (None, case_id)}
    parser.epilog = "\n".join(
        ["rule parameters (--rule-parameter NAME=VALUE) and their defaults:"]
        + [f"use case {case_id}:\n{named_parameters.listing(module.PARAMETERS)}"
           for case_id, module in modules.items()])
    if use_case in (None, "1"):
        parser.epilog += "\nThe threshold alerts of use case 1 read their thresholds from the workload file."
    named_parameters.add_argument(
        parser, "--rule-parameter",
        {name: parameter for module in modules.values() for name, parameter in module.PARAMETERS.items()},
        "a threshold, a count or a time of the rules that turn answers into decisions; the values used are "
        "recorded with the results, and results of changed values get their own run names")


def with_rule_parameters(use_case, changed):
    """The use case's CASE with some of its rule parameters changed; its "parameters" hold every value."""
    module = load()[use_case]
    try:
        return module.case(named_parameters.with_changes(module.PARAMETERS, dict(changed)))
    except ValueError as e:
        raise ValueError(f"use case {use_case}: {e}")


def rule_parameter_suffix(use_case, case):
    """What tells the runs of changed rule parameters apart in run names; empty at the defaults."""
    standard = named_parameters.defaults(load()[use_case].PARAMETERS)
    changed = [f"-{name}-{named_parameters.text_of(value)}" for name, value in case["parameters"].items()
               if value != standard[name]]
    text = "".join(changed)
    return text if len(text) <= 100 else f"-rules-{hashlib.sha256(text.encode()).hexdigest()[:12]}"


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
