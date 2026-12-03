import { useBenchmarkData } from "../hooks/useBenchmarkData";
import { descriptionOf, nameOf } from "../utils/catalog";

export function Pending() {
  return <span className="pending">awaiting rerun</span>;
}

export function Measured({ pending, children }) {
  return pending ? <Pending /> : children;
}

export function Sub({ children }) {
  return <div className="cell-sub">{children}</div>;
}

export function ParticipantName({ participant, workload, showId = true }) {
  const { catalog } = useBenchmarkData();
  const item = { ...participant, workload };
  const system = nameOf(catalog, "system", item);
  const configuration = nameOf(catalog, "configuration", item);
  const description = [
    descriptionOf(catalog, "system", item),
    descriptionOf(catalog, "configuration", item),
  ]
    .filter(Boolean)
    .join("\n\n");
  return (
    <span title={description || undefined}>
      {system} · {configuration}
      {showId && <div className="cell-id">{participant.key}</div>}
    </span>
  );
}
