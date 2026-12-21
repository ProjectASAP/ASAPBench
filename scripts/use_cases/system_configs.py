"""One config generator per system under benchmark: a system's parameters in a run description become the
scheduled runner's arguments for that system. Parameters each generator does not know are refused, so a typo in a
run description or a sweep axis fails before anything runs."""


def _refuse_unknown(system, parameters, known):
    unknown = sorted(set(parameters) - set(known))
    if unknown:
        raise ValueError(f"{system} has no parameters {unknown}; it takes {sorted(known)}")


def victoriametrics(parameters, binaries):
    """VictoriaMetrics single node: the reference every other system is compared against. Its flags apply to every
    VictoriaMetrics a point starts (reference or raw store), so run_description passes them to every point."""
    _refuse_unknown("victoriametrics", parameters, {"flags"})
    return ["--victoriametrics-only"]


def backend_arm(raw_retained=False, max_error=None, ignore_accuracy_guarantees=False):
    """The runner's arm name for these parameters (`raw`/`noraw`, `eps<max error>`, `ignore`)."""
    parts = ["raw" if raw_retained else "noraw"]
    if max_error is not None:
        parts.append(f"eps{max_error:g}")
    if ignore_accuracy_guarantees:
        parts.append("ignore")
    return "-".join(parts)


def asapquery_backend(parameters, binaries):
    """ASAPQuery-backend: plans with its control plane, runs one data plane; parts are merged into one plan."""
    _refuse_unknown("asapquery-backend", parameters,
                    {"raw_retained", "max_error", "ignore_accuracy_guarantees", "part_size", "flags"})
    arm = backend_arm(parameters.get("raw_retained", False), parameters.get("max_error"),
                      parameters.get("ignore_accuracy_guarantees", False))
    args = ["--arm", arm, "--backend-dir", binaries["asapquery-backend"],
            "--reuse-victoriametrics-run",
            *(f"--backend-flag={flag}" for flag in parameters.get("flags", []))]
    if "asapquery-backend-commit" in binaries:
        args += ["--accept-backend-commit", binaries["asapquery-backend-commit"]]
    if "merge-plans-script" in binaries:
        args += ["--merge-plans-script", binaries["merge-plans-script"]]
    if "part_size" in parameters:
        args += ["--part-size", str(parameters["part_size"])]
    return args


def asapquery(parameters, binaries):
    """ASAPQuery: its planner on the schedule's queries, its query engine in front of a VictoriaMetrics raw store."""
    _refuse_unknown("asapquery", parameters, {"ingestion_interval_ms", "engine_overrides"})
    args = ["--asapquery-only", "--asapquery-dir", binaries["asapquery"], "--reuse-victoriametrics-run"]
    if "ingestion_interval_ms" in parameters:
        args += ["--asapquery-ingestion-interval-ms", str(parameters["ingestion_interval_ms"])]
    for key, value in sorted(parameters.get("engine_overrides", {}).items()):
        args += [f"--asapquery-flag={key}={value}"]
    return args


GENERATORS = {"victoriametrics": victoriametrics, "asapquery-backend": asapquery_backend, "asapquery": asapquery}
