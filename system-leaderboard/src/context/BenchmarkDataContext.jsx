import { useCallback, useEffect, useMemo, useState } from "react";
import { loadPublishedSources, readLocalFile } from "../utils/loadJson";
import { SchemaViolation, baselineProblems } from "../utils/benchmarkRecord";
import { mergeCatalogs } from "../utils/catalog";
import { BenchmarkDataContext } from "./benchmarkDataContextValue";

const hasErrors = (source) =>
  source.problems.some((p) => p.severity === "error");

export function BenchmarkDataProvider({ children }) {
  const [published, setPublished] = useState([]);
  const [local, setLocal] = useState([]);
  const [rejected, setRejected] = useState([]);
  const [title, setTitle] = useState(null);
  const [description, setDescription] = useState(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState(null);

  useEffect(() => {
    let cancelled = false;

    loadPublishedSources()
      .then((data) => {
        if (cancelled) return;
        const problems = data.sources.flatMap((s) => s.problems);
        if (data.sources.some(hasErrors)) {
          throw new SchemaViolation(problems);
        }
        setPublished(data.sources);
        setTitle(data.title);
        setDescription(data.description);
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

  const addLocalFiles = useCallback(async (files) => {
    const read = [];
    const refused = [];
    for (const file of files) {
      try {
        const source = await readLocalFile(file);
        if (hasErrors(source)) refused.push(source);
        else read.push(source);
      } catch (err) {
        refused.push({
          name: file.name,
          problems: [
            {
              line: null,
              field: "(file)",
              severity: "error",
              message: err.message,
            },
          ],
        });
      }
    }
    setLocal((current) => [
      ...current.filter((s) => !read.some((r) => r.name === s.name)),
      ...read,
    ]);
    setRejected(refused);
  }, []);

  const removeLocal = useCallback((name) => {
    setLocal((current) => current.filter((s) => s.name !== name));
  }, []);

  const value = useMemo(() => {
    const sources = [...published, ...local];
    const records = sources.flatMap((s) => s.records);
    const problems = [
      ...sources.flatMap((s) => s.problems),
      ...baselineProblems(records),
    ];
    return {
      records,
      problems,
      catalog: mergeCatalogs(sources.map((s) => s.catalog)),
      sources,
      localSources: new Set(local.map((s) => s.name)),
      rejected,
      title,
      description,
      loading,
      error,
      addLocalFiles,
      removeLocal,
    };
  }, [
    published,
    local,
    rejected,
    title,
    description,
    loading,
    error,
    addLocalFiles,
    removeLocal,
  ]);

  return (
    <BenchmarkDataContext.Provider value={value}>
      {children}
    </BenchmarkDataContext.Provider>
  );
}
