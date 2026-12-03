import { Link } from "react-router-dom";
import { useBenchmarkData } from "../hooks/useBenchmarkData";
import { baselineIndex } from "../utils/metrics";
import { referenceName } from "../utils/catalog";

function BaselineLink({ records, item }) {
  const { catalog } = useBenchmarkData();
  if (item.mode === "exact") {
    return <span style={{ color: "#888" }}>reference</span>;
  }
  if (!item.baseline) return <span>-</span>;
  const label = referenceName(catalog, item.workload, item.baseline);
  const index = baselineIndex(records, item);
  if (index < 0) return <span title={item.baseline}>{label}</span>;
  return (
    <Link to={`/results/${index}`} title={item.baseline}>
      {label}
    </Link>
  );
}

export default BaselineLink;
