import { Link } from "react-router-dom";
import { baselineIndex } from "../utils/metrics";

function BaselineLink({ records, item }) {
  if (item.mode === "exact") {
    return <span style={{ color: "#888" }}>reference</span>;
  }
  if (!item.baseline) return <span>-</span>;
  const index = baselineIndex(records, item);
  if (index < 0) return <span>{item.baseline}</span>;
  return <Link to={`/results/${index}`}>{item.baseline}</Link>;
}

export default BaselineLink;
