import argparse
import json
import math
import os
import types
from typing import Any, NamedTuple


class Parameter(NamedTuple):
    default: Any
    meaning: str
    minimum: Any = None


def defaults(parameters):
    return {name: parameter.default for name, parameter in parameters.items()}


def one_value(text, like, minimum):
    if isinstance(like, str):
        return text
    whole = isinstance(like, int)
    value = int(text) if whole else float(text)
    least = minimum if minimum is not None else 1 if whole else 0
    if not math.isfinite(value) or value < least:
        raise ValueError(f"{text} is not a number of at least {least}")
    return value


def value_of(parameter, text):
    default = parameter.default
    if isinstance(default, tuple):
        return tuple(one_value(part.strip(), default[0], parameter.minimum) for part in text.split(","))
    return one_value(text, default, parameter.minimum)


def checked(parameters, changed):
    unknown = sorted(set(changed) - set(parameters))
    if unknown:
        raise ValueError(f"no parameter named {', '.join(unknown)}; the names are {', '.join(sorted(parameters))}")
    return changed


def with_changes(parameters, changed):
    return {**defaults(parameters), **checked(parameters, changed)}


def text_of(value):
    if isinstance(value, (tuple, list)):
        return ",".join(text_of(v) for v in value)
    if isinstance(value, float):
        short = f"{value:g}"
        return short if float(short) == value else repr(value)
    return str(value)


def listing(parameters):
    return "\n".join(f"  {name}={text_of(p.default)}\n      {p.meaning}" for name, p in parameters.items())


class HelpFormatter(argparse.HelpFormatter):
    def _fill_text(self, text, width, indent):
        if "\n" in text:
            return "\n".join(indent + line for line in text.splitlines())
        return super()._fill_text(text, width, indent)


def add_argument(parser, flag, parameters, about):
    def pair(text):
        name, equals, value = text.partition("=")
        if not equals:
            raise argparse.ArgumentTypeError(f"{text}: expected NAME=VALUE")
        try:
            checked(parameters, {name: value})
            return name, value_of(parameters[name], value)
        except ValueError as e:
            raise argparse.ArgumentTypeError(f"{text}: {e}")

    parser.add_argument(flag, action="append", type=pair, default=[], metavar="NAME=VALUE",
                        help=f"repeatable; {about}; the names and defaults are listed at the end of --help")


def settings(parameters):
    return types.SimpleNamespace(**defaults(parameters))


def use(chosen, parameters, changed):
    vars(chosen).update(with_changes(parameters, dict(changed)))


def add_experiment_argument(parser, parameters, origin):
    add_argument(parser, "--parameter", parameters, "a parameter of this script")
    parser.epilog = (f"Parameters of --parameter, with their defaults:\n{listing(parameters)}\n\n{origin}\n"
                     "Results made with other values cannot be compared with results made with these. The values\n"
                     "used are written to a JSON file next to the output.")


def write_used(path, script, values):
    script = os.path.basename(script)
    with open(path, "w") as f:
        json.dump({"script": script, "parameters": values}, f, indent=1)
        f.write("\n")


WORKLOAD_HELP = ("the parameters used go to a JSON file beside it that ends in .parameters.json, or, as a "
                 "directory named workloads holds only workloads, to workload-parameters/ beside that directory")


def path_beside_workload(workload_file):
    directory, name = os.path.split(os.path.abspath(workload_file))
    if os.path.basename(directory) == "workloads":
        directory = os.path.join(os.path.dirname(directory), "workload-parameters")
        os.makedirs(directory, exist_ok=True)
    return os.path.join(directory, os.path.splitext(name)[0] + ".parameters.json")
