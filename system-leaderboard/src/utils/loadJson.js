import { parseBenchmarkJsonl, SchemaViolation } from "./benchmarkRecord";

export async function loadBenchmarkData() {
  const response = await fetch(`${import.meta.env.BASE_URL}data/all.jsonl`);

  if (!response.ok) {
    throw new Error(
      `could not load data/all.jsonl: ${response.status} ${response.statusText}`,
    );
  }

  const text = await response.text();
  const { records, problems } = parseBenchmarkJsonl(text);

  if (problems.some((p) => p.severity === "error")) {
    throw new SchemaViolation(problems);
  }

  return { records, problems };
}
