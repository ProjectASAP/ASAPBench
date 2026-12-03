import { useBenchmarkData } from "../hooks/useBenchmarkData";
import { descriptionOf, nameOf } from "../utils/catalog";

const idStyle = { color: "#888", fontSize: "0.8em" };

export function CatalogName({ kind, item, showId = true }) {
  const { catalog } = useBenchmarkData();
  const name = nameOf(catalog, kind, item);
  const id =
    kind === "system"
      ? item.system
      : kind === "configuration"
        ? item.configuration
        : kind === "workload"
          ? item.workload
          : item.benchmark;
  const description = descriptionOf(catalog, kind, item);
  return (
    <span title={description ?? undefined}>
      {name}
      {showId && id && id !== name && <div style={idStyle}>{id}</div>}
    </span>
  );
}

export function SourceTag({ item }) {
  const { localSources } = useBenchmarkData();
  if (!localSources.has(item.source)) return null;
  return (
    <span
      title={`Opened locally from ${item.source}; not published`}
      style={{
        marginLeft: "6px",
        fontSize: "0.75em",
        padding: "1px 6px",
        borderRadius: "999px",
        background: "#fff3cd",
        border: "1px solid #e5c07b",
        color: "#856404",
      }}
    >
      local
    </span>
  );
}

export function InstancesWarning({ item }) {
  if (!(item.instances > 1)) return null;
  return (
    <div
      style={{ color: "#b35c00", fontSize: "0.8em" }}
      title="Each instance was written all the data: summed costs are not comparable with a single instance"
    >
      ⚠ {item.instances} instances
    </div>
  );
}
