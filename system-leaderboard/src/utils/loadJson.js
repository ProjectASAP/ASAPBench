import { parseBenchmarkJsonl } from "./benchmarkRecord";
import { emptyCatalog, isCatalog, catalogOf } from "./catalog";

const DATA = `${import.meta.env.BASE_URL}data/`;

async function fetchText(path, optional) {
  const response = await fetch(`${DATA}${path}`);
  if (!response.ok) {
    if (optional && response.status === 404) return null;
    throw new Error(
      `could not load data/${path}: ${response.status} ${response.statusText}`,
    );
  }
  const text = await response.text();
  if (optional && text.trimStart().startsWith("<")) return null;
  return text;
}

function withSource(parsed, name) {
  return {
    records: parsed.records.map((r) => ({ ...r, source: r.source ?? name })),
    problems: parsed.problems.map((p) => ({ ...p, source: name })),
  };
}

export async function loadPublishedSources() {
  const listing = await fetchText("sources.json", true);
  const manifest = listing
    ? JSON.parse(listing)
    : {
        sources: [
          { name: "all.jsonl", records: "all.jsonl", catalog: "catalog.json" },
        ],
      };
  const sources = [];
  for (const entry of manifest.sources ?? []) {
    const name = entry.name ?? entry.records;
    const text = await fetchText(entry.records, false);
    const parsed = withSource(parseBenchmarkJsonl(text), name);
    const catalogText = entry.catalog
      ? await fetchText(entry.catalog, true)
      : null;
    sources.push({
      name,
      local: false,
      ...parsed,
      catalog: catalogText
        ? catalogOf(JSON.parse(catalogText))
        : emptyCatalog(),
    });
  }
  return {
    title: manifest.title ?? null,
    description: manifest.description ?? null,
    sources,
  };
}

export async function readLocalFile(file) {
  const text = await file.text();
  const trimmed = text.trimStart();
  if (trimmed.startsWith("{") && !trimmed.includes("\n{")) {
    let parsed;
    try {
      parsed = JSON.parse(text);
    } catch {
      parsed = null;
    }
    if (parsed && isCatalog(parsed)) {
      return {
        name: file.name,
        local: true,
        records: [],
        problems: [],
        catalog: catalogOf(parsed),
      };
    }
  }
  return {
    name: file.name,
    local: true,
    ...withSource(parseBenchmarkJsonl(text), file.name),
    catalog: emptyCatalog(),
  };
}
