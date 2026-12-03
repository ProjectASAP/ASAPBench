const SECTIONS = ["benchmarks", "systems", "configurations", "workloads"];

export function emptyCatalog() {
  return {
    ...Object.fromEntries(SECTIONS.map((s) => [s, {}])),
    query_sets: {},
  };
}

export function isCatalog(value) {
  if (typeof value !== "object" || value === null) return false;
  if ("catalog_version" in value || "query_sets" in value) return true;
  return typeof value.catalog === "object" && value.catalog !== null;
}

function mergeQuerySets(base, extra) {
  for (const [key, declared] of Object.entries(extra ?? {})) {
    const current = base[key] ?? {};
    const participants = { ...(current.participants ?? {}) };
    for (const [name, participant] of Object.entries(
      declared?.participants ?? {},
    )) {
      participants[name] = { ...(participants[name] ?? {}), ...participant };
    }
    const fields = Object.fromEntries(
      Object.entries(declared ?? {}).filter(
        ([k, v]) => k !== "participants" && v != null,
      ),
    );
    base[key] = { ...current, ...fields, participants };
  }
  return base;
}

export function catalogOf(value) {
  const source = value?.catalog ?? value ?? {};
  const out = emptyCatalog();
  for (const section of SECTIONS) {
    Object.assign(out[section], source[section] ?? {});
  }
  mergeQuerySets(out.query_sets, value?.query_sets ?? source.query_sets);
  return out;
}

export function mergeCatalogs(catalogs) {
  const out = emptyCatalog();
  for (const catalog of catalogs) {
    for (const section of SECTIONS) {
      Object.assign(out[section], catalog?.[section] ?? {});
    }
    mergeQuerySets(out.query_sets, catalog?.query_sets);
  }
  return out;
}

function configurationEntry(catalog, system, configuration) {
  const found = catalog?.configurations ?? {};
  return (
    found[`${system}/${configuration}`] ??
    found[`${system}/*`] ??
    found[`*/${configuration}`] ??
    null
  );
}

export function entryOf(catalog, kind, item) {
  switch (kind) {
    case "system":
      return catalog?.systems?.[item.system] ?? null;
    case "configuration":
      return configurationEntry(catalog, item.system, item.configuration);
    case "workload":
      return catalog?.workloads?.[item.workload] ?? null;
    case "benchmark":
      return catalog?.benchmarks?.[item.benchmark] ?? null;
    default:
      return null;
  }
}

export function nameOf(catalog, kind, item) {
  const id =
    kind === "system"
      ? item.system
      : kind === "configuration"
        ? item.configuration
        : kind === "workload"
          ? item.workload
          : item.benchmark;
  return entryOf(catalog, kind, item)?.name ?? id ?? "—";
}

export function descriptionOf(catalog, kind, item) {
  return entryOf(catalog, kind, item)?.description ?? null;
}

export function recordName(catalog, item) {
  return `${nameOf(catalog, "system", item)} · ${nameOf(catalog, "configuration", item)}`;
}

export function referenceName(catalog, workload, key) {
  if (!key) return null;
  const [system, ...rest] = key.split("/");
  const configuration = rest.join("/");
  return recordName(catalog, { system, configuration, workload });
}
