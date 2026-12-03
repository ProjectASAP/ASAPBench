import Ajv from "ajv/dist/2020.js";
import addFormats from "ajv-formats";
import schema from "./schema.json" with { type: "json" };

export const SCHEMA_VERSION = schema["x-schema-version"];

export const READABLE_SCHEMA_VERSIONS = Object.freeze(
  schema.properties.schema_version.enum,
);

export const KNOWN_BENCHMARKS = Object.freeze(["one-shot", "periodic"]);

export const RECORD_KEYS = Object.freeze(Object.keys(schema.properties));

const KNOWN_KEYS = new Set(RECORD_KEYS);

const ONE_SHOT_ONLY = [
  "total_hot_seconds",
  "geomean_hot_seconds",
  "load_seconds",
  "data_size_bytes",
  "query_time",
];

const PERIODIC_ONLY = [
  "ingest_samples_per_second",
  "median_query_ms",
  "p99_query_ms",
  "cpu_seconds",
  "query_cpu_seconds",
  "ingest_cpu_seconds",
  "ingest_cpu_seconds_one_instance",
  "cpu_and_memory_comparable",
  "disk_bytes",
];

const RULE_FIELDS = [
  "benchmark",
  "mode",
  "baseline",
  "query_count",
  "answered_count",
  "matching_truth_count",
  "compared_count",
  "speedup_over_baseline",
  "decision_agreement",
  "queries",
  ...ONE_SHOT_ONLY,
  ...PERIODIC_ONLY,
];
const missingRuleFields = RULE_FIELDS.filter((f) => !KNOWN_KEYS.has(f));
if (missingRuleFields.length > 0) {
  throw new Error(
    `benchmarkRecord.js: the semantic rules name ${missingRuleFields.join(", ")}, ` +
      `which schema.json (v${SCHEMA_VERSION}) no longer defines. ` +
      `Update the rules to the current field names.`,
  );
}

const ajv = new Ajv({ allErrors: true, strict: false, verbose: true });
addFormats(ajv);

const validateStructure = ajv.compile(schema);

const fieldOf = (instancePath) =>
  instancePath === "" ? "(record)" : instancePath.slice(1).split("/").join(".");

function mapAjvErrors(errors, line) {
  const specific = errors.filter((e) => {
    if (e.keyword === "anyOf" || e.keyword === "oneOf") return false;
    if (e.keyword === "type" && e.params.type === "null") return false;
    return true;
  });
  const kept = specific.length > 0 ? specific : errors;

  const seen = new Set();
  const problems = [];
  for (const err of kept) {
    if (err.keyword === "required") {
      const key =
        err.instancePath === ""
          ? err.params.missingProperty
          : `${fieldOf(err.instancePath)}.${err.params.missingProperty}`;
      const dedupe = `required:${key}`;
      if (seen.has(dedupe)) continue;
      seen.add(dedupe);
      problems.push(problem(line, key, "error", "key missing from record"));
      continue;
    }

    const field = fieldOf(err.instancePath);
    const dedupe = `${field}:${err.keyword}`;
    if (seen.has(dedupe)) continue;
    seen.add(dedupe);

    let message;
    switch (err.keyword) {
      case "type":
        message = `expected ${err.params.type}, got ${describe(err.data)}`;
        break;
      case "enum":
        message = `not one of the permitted values: ${err.params.allowedValues.join(", ")}`;
        break;
      case "const":
        message = `expected ${JSON.stringify(err.params.allowedValue)}`;
        break;
      case "format":
        message = `not a well-formed ${err.params.format}`;
        break;
      default:
        message = err.message;
    }
    problems.push(problem(line, field, "error", message));
  }
  return problems;
}

function describe(value) {
  if (value === null) return "null";
  if (Array.isArray(value)) return "an array";
  return typeof value;
}

function problem(line, field, severity, message) {
  return { line, field, severity, message };
}

const isPlainObject = (v) =>
  typeof v === "object" && v !== null && !Array.isArray(v);
const isInteger = (v) => Number.isInteger(v);

export function validateRecord(raw, line) {
  const problems = [];

  if (!isPlainObject(raw)) {
    return [
      problem(
        line,
        "(record)",
        "error",
        `expected a JSON object, got ${describe(raw)}`,
      ),
    ];
  }

  if (!READABLE_SCHEMA_VERSIONS.includes(raw.schema_version)) {
    return [
      problem(
        line,
        "schema_version",
        "error",
        `expected one of ${READABLE_SCHEMA_VERSIONS.join(", ")}, got ${JSON.stringify(raw.schema_version)} — ` +
          `this file was written by a different version of system-leaderboard-data.py, not damaged`,
      ),
    ];
  }

  if (!validateStructure(raw)) {
    problems.push(...mapAjvErrors(validateStructure.errors, line));
  }

  for (const key of Object.keys(raw)) {
    if (!KNOWN_KEYS.has(key)) {
      problems.push(
        problem(line, key, "warning", "unrecognised key — newer schema?"),
      );
    }
  }

  const {
    mode,
    baseline,
    benchmark,
    query_count,
    answered_count,
    matching_truth_count,
    compared_count,
    queries,
  } = raw;

  if (mode === "exact" && baseline != null) {
    problems.push(
      problem(
        line,
        "baseline",
        "error",
        `an exact record is compared with nothing, got ${JSON.stringify(baseline)}`,
      ),
    );
  }
  if (mode === "approximate" && baseline == null) {
    problems.push(
      problem(
        line,
        "baseline",
        "warning",
        "an approximate record without an exact record to compare with",
      ),
    );
  }
  if (mode === "exact" && raw.speedup_over_baseline != null) {
    problems.push(
      problem(
        line,
        "speedup_over_baseline",
        "error",
        "present on an exact record, which has no baseline",
      ),
    );
  }
  if (
    mode === "exact" &&
    isPlainObject(raw.decision_agreement) &&
    Object.keys(raw.decision_agreement).length > 0
  ) {
    problems.push(
      problem(
        line,
        "decision_agreement",
        "warning",
        "decision agreement on an exact record",
      ),
    );
  }

  if (
    isInteger(query_count) &&
    isInteger(answered_count) &&
    answered_count > query_count
  ) {
    problems.push(
      problem(
        line,
        "answered_count",
        "error",
        `${answered_count} answered of only ${query_count} queries`,
      ),
    );
  }
  if (
    isInteger(compared_count) &&
    isInteger(answered_count) &&
    compared_count > answered_count
  ) {
    problems.push(
      problem(
        line,
        "compared_count",
        "error",
        `${compared_count} compared of only ${answered_count} answered`,
      ),
    );
  }
  if (
    isInteger(matching_truth_count) &&
    isInteger(compared_count) &&
    matching_truth_count > compared_count
  ) {
    problems.push(
      problem(
        line,
        "matching_truth_count",
        "error",
        `${matching_truth_count} matching of only ${compared_count} compared`,
      ),
    );
  }
  if (
    Array.isArray(queries) &&
    isInteger(query_count) &&
    queries.length !== query_count
  ) {
    problems.push(
      problem(
        line,
        "queries",
        "error",
        `${queries.length} entries, but query_count is ${query_count}`,
      ),
    );
  }

  if (!KNOWN_BENCHMARKS.includes(benchmark)) {
    problems.push(
      problem(
        line,
        "benchmark",
        "warning",
        `benchmark ${JSON.stringify(benchmark)} is shown in the tables only, without its own charts`,
      ),
    );
  }

  const otherFields =
    benchmark === "one-shot"
      ? PERIODIC_ONLY
      : benchmark === "periodic"
        ? ONE_SHOT_ONLY
        : [];
  for (const field of otherFields) {
    if (raw[field] != null) {
      problems.push(
        problem(
          line,
          field,
          "warning",
          `a ${benchmark} record does not measure this`,
        ),
      );
    }
  }

  return problems;
}

export class SchemaViolation extends Error {
  constructor(problems) {
    const errors = problems.filter((p) => p.severity === "error");
    const shown = errors
      .slice(0, 5)
      .map((p) => `  line ${p.line}: ${p.field} — ${p.message}`)
      .join("\n");
    const more = errors.length > 5 ? `\n  …and ${errors.length - 5} more` : "";
    super(
      `the records failed validation with ${errors.length} error(s):\n${shown}${more}`,
    );
    this.name = "SchemaViolation";
    this.problems = problems;
  }
}

export function parseBenchmarkJsonl(text) {
  const records = [];
  const problems = [];

  const lines = text.split(/\r?\n/);

  lines.forEach((rawLine, index) => {
    const line = index + 1;
    const trimmed = rawLine.trim();
    if (trimmed === "") return;

    let parsed;
    try {
      parsed = JSON.parse(trimmed);
    } catch (err) {
      problems.push(
        problem(line, "(json)", "error", `not valid JSON: ${err.message}`),
      );
      return;
    }

    const found = validateRecord(parsed, line);
    problems.push(...found);
    if (!found.some((p) => p.severity === "error")) {
      records.push(parsed);
    }
  });

  if (records.length === 0 && problems.length === 0) {
    problems.push(
      problem(0, "(file)", "error", "no records found — file is empty"),
    );
  }

  return { records, problems };
}

export function baselineProblems(records) {
  const exact = new Set(
    records
      .filter((r) => r.mode === "exact")
      .map((r) => `${r.workload}::${r.system}/${r.configuration}`),
  );
  return records
    .filter(
      (r) => r.baseline != null && !exact.has(`${r.workload}::${r.baseline}`),
    )
    .map((r) => ({
      ...problem(
        null,
        "baseline",
        "warning",
        `no exact record ${r.baseline} on ${r.workload} in the loaded results`,
      ),
      source: r.source,
    }));
}
