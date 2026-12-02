import { useEffect, useState } from "react";
import { loadBenchmarkData } from "../utils/loadJson";
import { BenchmarkDataContext } from "./benchmarkDataContextValue";

export function BenchmarkDataProvider({ children }) {
  const [records, setRecords] = useState([]);
  const [problems, setProblems] = useState([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState(null);

  useEffect(() => {
    let cancelled = false;

    loadBenchmarkData()
      .then((data) => {
        if (cancelled) return;
        setRecords(data.records);
        setProblems(data.problems);
      })
      .catch((err) => {
        if (!cancelled) setError(err);
      })
      .finally(() => {
        if (!cancelled) setLoading(false);
      });

    return () => {
      cancelled = true;
    };
  }, []);

  return (
    <BenchmarkDataContext.Provider
      value={{ records, problems, loading, error }}
    >
      {children}
    </BenchmarkDataContext.Provider>
  );
}
